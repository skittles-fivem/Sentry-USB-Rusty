//! Sentry Mate car control on the Pi (`docs/car-control-pi-design.md`).
//! Piece 2: the link to Sentry Mate's broker, the signed status, the system
//! verbs (`ping`, `cancel`, `log-sync`, `rotate-key`), the D.8 log and the
//! local pages' operations. Piece 3: the car verbs, run one at a time by the
//! serial executor (`exec`) over a BLE lease (`port`), with the Park gate on
//! fresh reads before every send, and the I.6 side effects (`sidefx`): the
//! auto-relock, the remote-start re-lock and the Sentry hold.
//!
//! Off by default: nothing connects until the owner pairs on the Pi's own
//! page, and the master switch "Accept commands from Sentry Mate" and every
//! group start off. Keys are exchanged only on that page, never over MQTT.

pub(crate) mod core;
pub(crate) mod env;
pub(crate) mod exec;
pub(crate) mod link;
pub(crate) mod port;
pub(crate) mod qr;
pub mod routes;
pub(crate) mod sidefx;
pub(crate) mod ui;
pub(crate) mod verbs;

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_exec;
#[cfg(test)]
mod tests_v12;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use sentryusb_carlink::encoding::Ulid;
use sentryusb_carlink::envelope::Topic;
use sentryusb_carlink::payload::ResStatus;
use tokio::sync::{Notify, mpsc, watch};

use self::core::{ConnectPlan, Core, CoreError, EnrolDraft, LinkConfig, Out, StopScope, WatchSlot};
use self::env::{Env, RealEnv};
use self::exec::{CarResult, Job, Observed, SideFx};
use self::link::{Host, LinkEvent, Msg, Outbox, Timing};
use self::port::{CarPort, Cancel, HelperPort};
use self::sidefx::{WatchDeps, WatchKind, WatchProgress};
use self::ui::*;

/// The state folder's name under `/mutable` (never in a backup, the support
/// bundle or the file manager, design P2.2).
pub(crate) const DIR_NAME: &str = "sentry-mate-control";
/// A car-code enrolment stays open this long.
const ENROL_MS: u64 = 10 * 60_000;
/// Wrong codes before an enrolment must be started again.
const ENROL_TRIES: u32 = 5;
/// The `dropped` summary pace (SPEC-Q50).
const DROP_FLUSH: Duration = Duration::from_secs(60);
/// A state that could not be opened is tried again this often (a transient
/// error such as `/mutable` not mounted yet).
const REOPEN_MS: u64 = 60_000;
/// I.6, answer Q98: after a start, a saved relock record waits this long
/// (monotonic) for the clock to be synced before it is dropped.
const RESUME_SYNC_WAIT_MS: u64 = 15 * 60_000;

pub(crate) fn state_root() -> PathBuf {
    PathBuf::from(format!("{}/{DIR_NAME}", sentryusb_config::mutable_dir()))
}

/// The link as the page shows it.
#[derive(Debug, Clone, Default)]
struct ConnState {
    state: &'static str,
    detail: Option<String>,
    since_ms: Option<u64>,
    retry_in_ms: Option<u64>,
}

/// A relock or remote-start watch.
struct WatchHandle {
    id: Ulid,
    kind: WatchKind,
    stop: Arc<Cancel>,
}

struct Enrol {
    token: String,
    draft: EnrolDraft,
    /// On [`Env::mono_ms`], so a step of the wall clock cannot stretch it.
    expires_mono_ms: u64,
    tries: u32,
}

pub(crate) struct Service {
    root: PathBuf,
    core: Mutex<Result<Core, String>>,
    /// When the state was last opened, or tried ([`Env::mono_ms`]).
    opened_mono_ms: Mutex<u64>,
    env: Arc<dyn Env>,
    outbox: Arc<Outbox>,
    link_cfg: watch::Sender<Option<LinkConfig>>,
    poke: Notify,
    conn: Mutex<ConnState>,
    enrol: Mutex<Option<Enrol>>,
    /// The paced `log-sync` job: (next n, last n).
    log_job: Mutex<Option<(u64, u64)>>,
    events: mpsc::UnboundedSender<LinkEvent>,
    /// The way to the car (the BLE helper; a simulated car in tests).
    port: Arc<dyn CarPort>,
    /// The BLE mutex: the executor holds it for a whole command, a watch for
    /// one poll or one send (P3.6).
    ble: Arc<tokio::sync::Mutex<()>>,
    /// The car verb running now and its cancel flag.
    running: Mutex<Option<(Ulid, Arc<Cancel>)>>,
    watches: Mutex<Vec<WatchHandle>>,
    /// This service, once it is `'static` (tasks need it).
    me: OnceLock<&'static Service>,
    /// keep-awake's own `/tmp` Sentry hold flag (removed by a remote sentry-off).
    keep_awake_flag: PathBuf,
    /// Tests have no broker: unless this is set, an `accepted` counts as
    /// published when it is queued (the real link marks it once written).
    #[cfg(test)]
    hold_publish: std::sync::atomic::AtomicBool,
}

static SERVICE: OnceLock<&'static Service> = OnceLock::new();

/// The running service (None in `--dev`, or before `spawn`).
pub(crate) fn service() -> Option<&'static Service> {
    SERVICE.get().copied()
}

/// Start the service: open the state and run the link and the service loop.
/// The link connects only while paired.
pub fn spawn() {
    if SERVICE.get().is_some() {
        return;
    }
    let (svc, events) = Service::new(&state_root(), Arc::new(RealEnv::new()), Arc::new(HelperPort::default()));
    let svc: &'static Service = Box::leak(Box::new(svc));
    let _ = svc.me.set(svc);
    if SERVICE.set(svc).is_err() {
        return;
    }
    svc.resume_watches();
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    tokio::spawn(link::run(svc.link_cfg.subscribe(), host, svc.outbox.clone(), Timing::default()));
    tokio::spawn(service_loop(svc, events));
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Service {
    fn new(root: &Path, env: Arc<dyn Env>, port: Arc<dyn CarPort>) -> (Service, mpsc::UnboundedReceiver<LinkEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let outbox = Arc::new(Outbox::default());
        let (core, outs, cfg) = match Core::open(root, &*env) {
            Ok((core, outs)) => {
                let cfg = core.link_config();
                (Ok(core), outs, cfg)
            }
            Err(e) => {
                tracing::error!("Sentry Mate control is off: could not open its state: {}", e.msg);
                (Err(format!("Could not open the car-control state: {}", e.msg)), Vec::new(), None)
            }
        };
        let (link_cfg, _) = watch::channel(cfg);
        let svc = Service {
            root: root.to_path_buf(),
            opened_mono_ms: Mutex::new(env.mono_ms()),
            core: Mutex::new(core),
            env,
            outbox,
            link_cfg,
            poke: Notify::new(),
            conn: Mutex::new(ConnState { state: "off", ..ConnState::default() }),
            enrol: Mutex::new(None),
            log_job: Mutex::new(None),
            events,
            port,
            ble: Arc::new(tokio::sync::Mutex::new(())),
            running: Mutex::new(None),
            watches: Mutex::new(Vec::new()),
            me: OnceLock::new(),
            keep_awake_flag: PathBuf::from(sentryusb_tesla_ble::command::SENTRY_HOLD_FLAG),
            #[cfg(test)]
            hold_publish: std::sync::atomic::AtomicBool::new(false),
        };
        svc.dispatch(outs);
        (svc, rx)
    }

    /// A service on `root` with no tasks (tests, and the route tests of step B).
    #[cfg(test)]
    pub(crate) fn for_tests(root: &Path, env: Arc<dyn Env>) -> &'static Service {
        Self::for_tests_with(root, env, Arc::new(sim::NoCar), None)
    }

    /// A service with a car port (and keep-awake's flag at `flag`); car verbs
    /// run as tasks on the current runtime.
    #[cfg(test)]
    pub(crate) fn for_tests_with(
        root: &Path,
        env: Arc<dyn Env>,
        port: Arc<dyn CarPort>,
        flag: Option<PathBuf>,
    ) -> &'static Service {
        let mut svc = Service::new(root, env, port).0;
        if let Some(f) = flag {
            svc.keep_awake_flag = f;
        }
        let svc: &'static Service = Box::leak(Box::new(svc));
        let _ = svc.me.set(svc);
        svc.resume_watches();
        svc
    }

    /// Run `f` on the core. A fatal core error stops the service (link off).
    fn with_core<R>(&self, f: impl FnOnce(&mut Core, &dyn Env) -> Result<R, CoreError>) -> Result<R, String> {
        let mut g = lock(&self.core);
        let core = g.as_mut().map_err(|e| e.clone())?;
        match f(core, &*self.env) {
            Ok(r) => Ok(r),
            Err(e) if e.fatal => {
                tracing::error!("Sentry Mate control stopped: {}", e.msg);
                // G.5: nothing runs on once the service has stopped; in the
                // failed state the owner's master switch can no longer reach it.
                core.stop_flags(&StopScope::All);
                *g = Err(format!("Car control stopped: {}", e.msg));
                drop(g);
                self.stop(&StopScope::All);
                self.link_cfg.send_replace(None);
                self.outbox.clear();
                Err(e.msg)
            }
            Err(e) => Err(e.msg),
        }
    }

    /// Like `with_core` for the page's operations.
    fn ui<R>(&self, f: impl FnOnce(&mut Core, &dyn Env) -> Result<R, UiError>) -> Result<R, UiError> {
        let mut g = lock(&self.core);
        let core = g.as_mut().map_err(|e| UiError::not_running(e.clone()))?;
        f(core, &*self.env)
    }

    fn dispatch(&self, outs: Vec<Out>) {
        for o in outs {
            match o {
                Out::Res(bytes) => self.outbox.push(Msg::new(Topic::Res, bytes)),
                // I.2, answer Q59: a re-publish (dup) is skipped while the same
                // result still waits in the outbox.
                Out::Final { id, bytes, dup } => {
                    let m = Msg { dup, ack: Some(id.as_str().to_string()), ..Msg::new(Topic::Res, bytes) };
                    if dup { self.outbox.push_unless_queued(m) } else { self.outbox.push(m) }
                }
                Out::Accepted { id, bytes, dup, sent } => {
                    #[cfg(test)]
                    if !self.hold_publish.load(std::sync::atomic::Ordering::SeqCst) {
                        sent.mark(self.env.mono_ms());
                    }
                    let m = Msg { dup, ack: Some(format!("{}.a", id.as_str())), sent: Some(sent), ..Msg::new(Topic::Res, bytes) };
                    if dup { self.outbox.push_unless_queued(m) } else { self.outbox.push(m) }
                }
                Out::Log(bytes) => self.outbox.push(Msg::new(Topic::Log, bytes)),
                Out::Status { epoch, bytes } => self.outbox.push(Msg { epoch: Some(epoch), ..Msg::new(Topic::Status, bytes) }),
                // SPEC-Q51: a newer log-sync replaces the batches still owed.
                Out::LogSync { from_n, upto_n } => *lock(&self.log_job) = Some((from_n, upto_n)),
                Out::Run(job) => self.start_job(*job),
                Out::Stop(scope) => self.stop(&scope),
                Out::DropWatches => self.drop_watch_handles(),
            }
        }
    }

    // ------------------------------------------------------------ car verbs (piece 3)

    /// Start the executor for an accepted car verb. Its cancel flag comes
    /// with the job (made by the core), so a stop that landed before this ran
    /// is already set and the executor sends nothing.
    fn start_job(&self, job: Job) {
        *lock(&self.running) = Some((job.head.id, Arc::clone(&job.cancel)));
        match (self.me.get().copied(), tokio::runtime::Handle::try_current()) {
            (Some(me), Ok(h)) => {
                h.spawn(me.run_job(job));
            }
            _ => {
                let r = CarResult {
                    status: ResStatus::Failed,
                    code: "internal".into(),
                    msg: Some("the executor is not running".into()),
                    woke: false,
                    attempts: 0,
                    before: Default::default(),
                    after: Default::default(),
                    may_have_run: false,
                };
                self.job_done(&job, r);
            }
        }
    }

    async fn run_job(&'static self, job: Job) {
        let fx = ServiceFx(self);
        let r = {
            let _g = self.ble.lock().await;
            exec::run(&job, &*self.port, &*self.env, &job.cancel, &fx).await
        };
        let _ = tokio::task::spawn_blocking(move || self.job_done(&job, r)).await;
    }

    /// The executor finished: side effects, then the final.
    fn job_done(&self, job: &Job, r: CarResult) {
        let verb = job.resolved.row.verb;
        let done = r.status == ResStatus::Done;
        // When the watch record was saved, before the send (I.6).
        let saved = WatchKind::of_verb(verb)
            .and_then(|k| sidefx::read_watch_record(&self.root, k))
            .filter(|rec| rec.id == job.head.id.as_str() && rec.saved_ms > 0)
            .map_or(self.env.now_ms(), |rec| rec.saved_ms);
        match verb {
            // I.6 Undo (answers Q83, Q91): only this command's own hold, only
            // when the final is not `done` and nothing that may have run was
            // written. A `done` (the asleep `already` included) keeps it.
            "sentry-off" if !done && !r.may_have_run => {
                if let Err(e) = sidefx::clear_hold_of(&self.root, job.head.id.as_str(), "sentry-off was not run") {
                    tracing::warn!("Sentry Mate control: could not remove the Sentry hold: {e}");
                }
            }
            "sentry-on" if done => self.clear_hold("Sentry Mate turned Sentry Mode on"),
            // I.6, answer Q90: an unlock that ended `done` starts its watch,
            // also when a cancel arrived first (a cancel never prevents one).
            "unlock" if done => {
                let window = self.with_core(|c, _| Ok(c.relock_s())).unwrap_or(sentryusb_carlink::state::RELOCK_DEFAULT_S);
                self.start_watch(job.head.id, WatchKind::Unlock, u64::from(window) * 1000, None, saved);
            }
            // I.6, answer Q96: a remote-start the car ran always gets its
            // re-lock (master off and unpair still keep it from starting).
            "remote-start" if done => {
                self.start_watch(job.head.id, WatchKind::RemoteStart, sidefx::REMOTE_START_WINDOW_MS, None, saved);
            }
            // I.6, SPEC-Q97: the unlock watch ends once a lock has worked, not
            // when it is accepted.
            "lock" if done => self.stop_watches(|w| w.kind == WatchKind::Unlock),
            _ => {}
        }
        // SPEC-Q98: the record of a watch that did not start is not kept.
        if let Some(kind) = WatchKind::of_verb(verb)
            && !lock(&self.watches).iter().any(|w| w.id == job.head.id && w.kind == kind)
        {
            sidefx::remove_watch_record(&self.root, kind, job.head.id.as_str());
        }
        if done {
            self.env.after_car_done();
        }
        let outs = self.with_core(|c, e| c.finish_car(job, &r, e));
        {
            let mut run = lock(&self.running);
            if run.as_ref().is_some_and(|(id, _)| *id == job.head.id) {
                *run = None;
            }
        }
        if let Ok(outs) = outs {
            self.changed(outs);
        }
    }

    fn clear_hold(&self, why: &str) {
        if let Err(e) = sidefx::clear_hold(&self.root, why) {
            tracing::warn!("Sentry Mate control: could not remove the Sentry hold: {e}");
        }
    }

    /// Start a watch. `end_wall_ms`: a watch resumed after a restart keeps
    /// its old end (answer Q98); otherwise it ends `window_ms` from now. The
    /// window itself runs on the monotonic clock (I.6). `saved_ms`: when its
    /// record was first saved (kept for the restart age check).
    fn start_watch(&self, id: Ulid, kind: WatchKind, window_ms: u64, end_wall_ms: Option<u64>, saved_ms: u64) -> bool {
        let (Some(me), Ok(h)) = (self.me.get().copied(), tokio::runtime::Handle::try_current()) else { return false };
        // A new watch of the same kind replaces the old one.
        self.stop_watches(|w| w.kind == kind);
        let stop = Cancel::new();
        let progress = WatchProgress::new();
        // Registered under the core's lock, which refuses it while the master
        // switch is off or the Pi is unpaired (G.5); a stop after this sets `stop`.
        let slot = WatchSlot { id, stop: Arc::clone(&stop), why: kind.why(), progress: Arc::clone(&progress) };
        if !self.with_core(|c, _| Ok(c.watch_started(slot))).unwrap_or(false) {
            return false;
        }
        lock(&self.watches).push(WatchHandle { id, kind, stop: Arc::clone(&stop) });
        let end_wall = end_wall_ms.unwrap_or_else(|| self.env.now_ms().saturating_add(window_ms));
        let window_ms = end_wall.saturating_sub(self.env.now_ms()).min(window_ms);
        if let Err(e) = sidefx::write_watch_record(&self.root, kind, id.as_str(), saved_ms, Some(end_wall)) {
            tracing::warn!("Sentry Mate control: could not save the relock watch: {e}");
        }
        let deps = WatchDeps {
            port: Arc::clone(&self.port),
            env: Arc::clone(&self.env),
            ble: Arc::clone(&self.ble),
            stop: Arc::clone(&stop),
            fx: Arc::new(ServiceFx(me)),
            progress,
        };
        h.spawn(async move {
            let r = sidefx::watch(kind, window_ms, &deps).await;
            let _ = tokio::task::spawn_blocking(move || {
                lock(&me.watches).retain(|w| !Arc::ptr_eq(&w.stop, &stop));
                sidefx::remove_watch_record(&me.root, kind, id.as_str());
                let outs = me.with_core(|c, e| {
                    // A watch master off or unpair dropped has its entry already.
                    if !c.watch_ended(id, &stop) {
                        return Ok(Vec::new());
                    }
                    match r {
                        Some((status, code, attempts)) => c.relock_log(id, kind.why(), status, code, attempts, e),
                        None => Ok(Vec::new()),
                    }
                });
                if let Ok(outs) = outs {
                    me.changed(outs);
                }
            })
            .await;
        });
        true
    }

    /// I.6, answer Q98: after a restart, a relock watch whose record is still
    /// in the control folder runs again for what is left of its window (a
    /// whole window when the command was still running), only with the master
    /// switch on and the Pi paired, and only once the clock is synced: the age
    /// check (≤ 15 min since the record was saved) is made on the synced clock
    /// right before the watch resumes. Sync is awaited for at most 15 min of
    /// monotonic time after the start. A record that does not resume is
    /// dropped with a `relock` `failed`/`internal` entry `dropped:"restart"`.
    fn resume_watches(&self) {
        let mut recs = Vec::new();
        for kind in [WatchKind::Unlock, WatchKind::RemoteStart] {
            let Some(rec) = sidefx::read_watch_record(&self.root, kind) else { continue };
            match Ulid::parse(&rec.id) {
                Ok(id) => recs.push((kind, id, rec)),
                Err(_) => sidefx::remove_watch_record(&self.root, kind, &rec.id),
            }
        }
        if recs.is_empty() {
            return;
        }
        let (Some(me), Ok(h)) = (self.me.get().copied(), tokio::runtime::Handle::try_current()) else { return };
        let started = self.env.mono_ms();
        h.spawn(async move {
            while !me.env.clock_synced() && me.env.mono_ms().saturating_sub(started) < RESUME_SYNC_WAIT_MS {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let _ = tokio::task::spawn_blocking(move || {
                for (kind, id, rec) in recs {
                    me.resume_one(kind, id, &rec);
                }
            })
            .await;
        });
    }

    fn resume_one(&self, kind: WatchKind, id: Ulid, rec: &sidefx::WatchRecord) {
        let synced = self.env.clock_synced();
        let now = self.env.now_ms();
        let young = synced && rec.saved_ms > 0 && now.checked_sub(rec.saved_ms).is_some_and(|a| a <= sidefx::RECORD_MAX_AGE_MS);
        let window = match kind {
            WatchKind::Unlock => {
                let s = self.with_core(|c, _| Ok(c.relock_s())).unwrap_or(sentryusb_carlink::state::RELOCK_DEFAULT_S);
                u64::from(s) * 1000
            }
            WatchKind::RemoteStart => sidefx::REMOTE_START_WINDOW_MS,
        };
        // The command was still running: a whole window from now.
        let end = rec.end_wall_ms.unwrap_or_else(|| now.saturating_add(window));
        if young && self.start_watch(id, kind, window, Some(end), rec.saved_ms) {
            tracing::warn!("Sentry Mate control: the relock watch of {} resumed after a restart", rec.id);
            return;
        }
        tracing::warn!(
            "Sentry Mate control: the relock watch of {} was dropped after a restart; the car was not locked again",
            rec.id
        );
        sidefx::remove_watch_record(&self.root, kind, &rec.id);
        if let Ok(outs) = self.with_core(|c, e| c.relock_dropped_at_restart(id, kind.why(), e)) {
            self.changed(outs);
        }
    }

    fn stop_watches(&self, pick: impl Fn(&WatchHandle) -> bool) {
        for w in lock(&self.watches).iter().filter(|w| pick(w)) {
            w.stop.set();
        }
    }

    /// `cancel`, master off, unpair: the running command stops before its
    /// next BLE send. Never a relock watch (I.6).
    fn stop(&self, scope: &StopScope) {
        let named = |id: &Ulid| match scope {
            StopScope::All => true,
            StopScope::Ids(ids) => ids.contains(id),
        };
        if let Some((id, c)) = lock(&self.running).as_ref()
            && named(id)
        {
            c.set();
        }
    }

    /// Master off, unpair, repeat pairing: every relock watch ends with no
    /// send (the core wrote each one's `dropped` entry).
    fn drop_watch_handles(&self) {
        self.stop_watches(|_| true);
    }

    /// The 1 s check of the Sentry hold: the telemetry gate file shows the car
    /// left P (age ≤ 30 s), in a reading made after the hold was set
    /// (SPEC-Q92).
    fn hold_tick(&self) {
        let Some(since) = sidefx::hold_state(&self.root) else { return };
        if matches!(
            sidefx::gate_file_gear(&*self.env, 30_000, since),
            Some(sentryusb_carlink::payload::Gear::R | sentryusb_carlink::payload::Gear::N | sentryusb_carlink::payload::Gear::D)
        ) {
            self.clear_hold("the car left Park");
        }
    }

    /// The page's "Release the Sentry hold".
    pub(crate) fn release_hold(&self) -> Result<View, UiError> {
        sidefx::clear_hold(&self.root, "released on the Pi page")
            .map_err(|e| UiError::internal(format!("Could not release the Sentry hold: {e}")))?;
        self.poke.notify_one();
        Ok(self.view())
    }

    #[cfg(test)]
    pub(crate) fn watch_count(&self) -> usize {
        lock(&self.watches).len()
    }

    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        lock(&self.running).is_some()
    }

    /// After a change on the page: a status soon (the 2 s spacing applies).
    fn changed(&self, outs: Vec<Out>) {
        self.dispatch(outs);
        self.poke.notify_one();
    }

    // ------------------------------------------------------------ periodic work

    fn status_tick(&self) {
        if let Ok(o) = self.with_core(|c, e| c.status_if_due(e)) {
            self.dispatch(o.into_iter().collect());
        }
    }

    fn flush_drops(&self) {
        let now = self.env.now_ms();
        if let Ok(o) = self.with_core(|c, _| c.flush_drops(now)) {
            self.dispatch(o.into_iter().collect());
        }
    }

    /// One `log-sync` batch per call (one per second, SPEC-Q29), only while
    /// connected and only once the previous `log` message has left the outbox
    /// (the link sends one `log` at a time, after every answer and status).
    fn log_sync_step(&self) {
        let Some((from, upto)) = *lock(&self.log_job) else { return };
        if self.outbox.has_log_waiting() {
            return;
        }
        let up = self.with_core(|c, _| Ok(c.current_epoch().is_some())).unwrap_or(false);
        if !up {
            return;
        }
        match self.with_core(|c, _| c.log_batch(from, upto)) {
            Ok(Some((out, next))) => {
                let mut job = lock(&self.log_job);
                // Only when no newer request replaced this job meanwhile.
                if *job == Some((from, upto)) {
                    *job = (next <= upto).then_some((next, upto));
                    drop(job);
                    self.dispatch(vec![out]);
                }
            }
            Ok(None) | Err(_) => {
                let mut job = lock(&self.log_job);
                if *job == Some((from, upto)) {
                    *job = None;
                }
            }
        }
    }

    fn on_event(&self, ev: LinkEvent) {
        let now = self.env.now_ms();
        let mut c = lock(&self.conn);
        match &ev {
            LinkEvent::Off => *c = ConnState { state: "off", ..ConnState::default() },
            LinkEvent::Connecting => {
                c.state = "connecting";
                c.retry_in_ms = None;
            }
            LinkEvent::Up { broker, .. } => {
                *c = ConnState { state: "connected", detail: Some(broker.clone()), since_ms: Some(now), retry_in_ms: None };
            }
            LinkEvent::Down { error, retry_in_ms, .. } => {
                *c = match error {
                    Some(e) => ConnState { state: "error", detail: Some(e.clone()), since_ms: Some(now), retry_in_ms: *retry_in_ms },
                    None => ConnState { state: "connecting", ..ConnState::default() },
                };
            }
            LinkEvent::StatusStale { .. } => {}
        }
        drop(c);
        if let LinkEvent::Down { epoch: Some(epoch), .. } = ev {
            let _ = self.with_core(|core, _| {
                core.link_down(epoch);
                Ok(())
            });
        }
        if let LinkEvent::StatusStale { epoch } = ev {
            let _ = self.with_core(|core, _| {
                core.status_stale(epoch);
                Ok(())
            });
            self.status_tick();
        }
    }

    /// Try to open a state that could not be opened (or stopped after a
    /// fatal error) again, at most every [`REOPEN_MS`]. Fail closed each time.
    fn retry_open(&self) {
        let mut g = lock(&self.core);
        if g.is_ok() {
            return;
        }
        let now = self.env.mono_ms();
        let mut at = lock(&self.opened_mono_ms);
        if now.saturating_sub(*at) < REOPEN_MS {
            return;
        }
        *at = now;
        drop(at);
        match Core::open(&self.root, &*self.env) {
            Ok((core, outs)) => {
                tracing::info!("Sentry Mate control: its state opened again");
                let cfg = core.link_config();
                *g = Ok(core);
                drop(g);
                self.outbox.clear();
                *lock(&self.log_job) = None;
                self.link_cfg.send_replace(cfg);
                self.changed(outs);
            }
            Err(e) => {
                tracing::warn!("Sentry Mate control is still off: {}", e.msg);
                *g = Err(format!("Could not open the car-control state: {}", e.msg));
            }
        }
    }

    /// The link off and nothing waiting: before a change to the pairing or
    /// the Pi key, so nothing signed for the old one goes out (design P2.7).
    fn link_off(&self) {
        self.link_cfg.send_replace(None);
        self.outbox.clear();
        *lock(&self.log_job) = None;
    }

    /// The link back to whatever the core says now (after success or failure).
    fn link_from_core(&self) {
        let cfg = lock(&self.core).as_ref().ok().and_then(|c| c.link_config());
        self.link_cfg.send_replace(cfg);
    }

    // ------------------------------------------------------------ the page (interface for step B)

    pub(crate) fn view(&self) -> View {
        let g = lock(&self.core);
        let mut v = match g.as_ref() {
            Ok(core) => core.view(&*self.env),
            Err(e) => failed_view(e, &*self.env, &self.root),
        };
        drop(g);
        let c = lock(&self.conn).clone();
        if v.paired.is_some() && v.state == "ok" {
            v.connection.state = if c.state.is_empty() { "off" } else { c.state };
            v.connection.detail = c.detail;
            v.connection.since_ms = c.since_ms;
            v.connection.retry_in_ms = c.retry_in_ms;
        }
        v.connection.outbox = self.outbox.len();
        v.connection.outbox_dropped = self.outbox.dropped();
        v
    }

    pub(crate) fn preview_sm_key(&self, sm_key: &str) -> Result<KeyPreview, UiError> {
        self.ui(|c, e| c.preview_sm_key(sm_key, e))
    }

    /// B.2 step 2. The old link (if any) ends, the outbox is cleared, and the
    /// link starts with the new login.
    pub(crate) fn pair(&self, req: PairRequest) -> Result<View, UiError> {
        // The checks first: a form error leaves the running link alone.
        let mut g = lock(&self.core);
        let core = g.as_mut().map_err(|e| UiError::not_running(e.clone()))?;
        let plan = core.pair_check(&req, &*self.env)?;
        self.link_off();
        let r = core.pair_commit(plan, &*self.env);
        drop(g);
        // A repeat pairing is unpair then pair (I.1): the running command and
        // every watch stop (no effect when nothing ran).
        self.stop(&StopScope::All);
        self.drop_watch_handles();
        self.link_from_core();
        let (outs, _) = r?;
        self.changed(outs);
        Ok(self.view())
    }

    /// I.1: the link ends (DISCONNECT) and nothing is published afterwards,
    /// also when a write fails half way.
    pub(crate) fn unpair(&self) -> Result<View, UiError> {
        if !self.ui(|c, _| Ok(c.is_paired()))? {
            return Err(UiError::not_paired());
        }
        self.link_off();
        let r = self.ui(|c, e| c.unpair(e));
        // G.5: the running command and every watch stop.
        self.stop(&StopScope::All);
        self.drop_watch_handles();
        self.link_from_core();
        r?;
        Ok(self.view())
    }

    /// SPEC-Q64: the local way out of a state that cannot be opened. Wipes
    /// the pairing and every switch (the log and the Pi key stay) and opens
    /// the state again, unpaired and off.
    pub(crate) fn reset(&self) -> Result<View, UiError> {
        let mut g = lock(&self.core);
        if g.is_ok() {
            return Err(UiError::conflict("Sentry Mate control is running. Use Unpair instead"));
        }
        self.link_off();
        *lock(&self.enrol) = None;
        core::reset_state(&self.root, self.env.now_ms())
            .map_err(|e| UiError::internal(format!("Could not reset Sentry Mate control: {}", e.msg)))?;
        *lock(&self.opened_mono_ms) = self.env.mono_ms();
        match Core::open(&self.root, &*self.env) {
            Ok((mut core, outs)) => {
                let noted = core.note_reset(&*self.env);
                let cfg = core.link_config();
                *g = Ok(core);
                drop(g);
                self.link_cfg.send_replace(cfg);
                self.changed(outs);
                if let Err(e) = noted {
                    tracing::warn!("Sentry Mate control: the reset was not logged: {}", e.msg);
                }
            }
            Err(e) => {
                *g = Err(format!("Could not open the car-control state: {}", e.msg));
                return Err(UiError::internal(format!("Reset, but the state still cannot be opened: {}", e.msg)));
            }
        }
        Ok(self.view())
    }

    pub(crate) fn set_link(&self, req: LinkUpdate) -> Result<View, UiError> {
        let cfg = self.ui(|c, _| c.set_link(&req))?;
        self.link_cfg.send_replace(Some(cfg));
        Ok(self.view())
    }

    /// B.3 New Pi key: messages signed by the old key are dropped and the link
    /// reconnects (the will is signed again).
    pub(crate) fn new_pi_key(&self) -> Result<View, UiError> {
        self.ui(|_, _| Ok(()))?;
        self.link_off();
        let r = self.ui(|c, e| c.new_pi_key(e));
        self.link_from_core();
        let (outs, _) = r?;
        self.changed(outs);
        Ok(self.view())
    }

    pub(crate) fn set_settings(&self, req: SettingsUpdate) -> Result<View, UiError> {
        let outs = self.ui(|c, e| c.set_settings(&req, e))?;
        self.changed(outs);
        Ok(self.view())
    }

    /// B.5 Add person: the QR's URI and the secret are shown once.
    pub(crate) fn cc_begin(&self, label: &str) -> Result<EnrolStart, UiError> {
        let (draft, slot, uri, secret) = self.ui(|c, _| c.cc_begin(label))?;
        let mut t = [0u8; 16];
        getrandom::fill(&mut t).map_err(|_| UiError::internal("random source failed"))?;
        let token = sentryusb_carlink::encoding::hex_lower(&t);
        // One enrolment at a time: a new one replaces (and zeroizes) the old.
        *lock(&self.enrol) = Some(Enrol { token: token.clone(), draft, expires_mono_ms: self.env.mono_ms() + ENROL_MS, tries: 0 });
        Ok(EnrolStart { token, slot, uri, secret })
    }

    pub(crate) fn cc_finish(&self, token: &str, code: &str) -> Result<View, UiError> {
        let mut en = lock(&self.enrol);
        let now = self.env.mono_ms();
        let valid = en.as_ref().is_some_and(|e| {
            crate::mqtt_wire::ct_eq(e.token.as_bytes(), token.as_bytes()) && now <= e.expires_mono_ms
        });
        if !valid {
            if en.as_ref().is_some_and(|e| now > e.expires_mono_ms) {
                *en = None;
            }
            return Err(UiError::conflict("This enrolment has ended. Add the person again"));
        }
        let Some(e) = en.as_mut() else { return Err(UiError::conflict("This enrolment has ended. Add the person again")) };
        match self.ui(|c, env| c.cc_finish(&e.draft, code, env)) {
            Ok(outs) => {
                *en = None;
                drop(en);
                self.changed(outs);
                Ok(self.view())
            }
            Err(err) => {
                if err.code == "bad_request" {
                    e.tries += 1;
                    if e.tries >= ENROL_TRIES {
                        *en = None;
                    }
                }
                Err(err)
            }
        }
    }

    /// Forget an enrolment whose 10 minutes are over (its secret too).
    fn expire_enrol(&self) {
        let t = self.env.mono_ms();
        let mut en = lock(&self.enrol);
        if en.as_ref().is_some_and(|e| t > e.expires_mono_ms) {
            *en = None;
        }
    }

    pub(crate) fn cc_remove(&self, slot: &str) -> Result<View, UiError> {
        let outs = self.ui(|c, e| c.cc_remove(slot, e))?;
        self.changed(outs);
        Ok(self.view())
    }

    pub(crate) fn cc_required(&self, on: bool) -> Result<View, UiError> {
        let outs = self.ui(|c, e| c.cc_required(on, e))?;
        self.changed(outs);
        Ok(self.view())
    }

    pub(crate) fn log_page(&self, before_n: Option<u64>, limit: usize) -> Result<LogPage, UiError> {
        self.ui(|c, _| c.log_page(before_n, limit))
    }

    pub(crate) fn log_verify(&self) -> LogVerify {
        match lock(&self.core).as_ref() {
            Ok(c) => c.log_verify(),
            Err(e) => LogVerify { ok: false, entries: 0, error: Some(e.clone()) },
        }
    }

    #[cfg(test)]
    pub(crate) fn outbox(&self) -> &Arc<Outbox> {
        &self.outbox
    }

    #[cfg(test)]
    pub(crate) fn link_config(&self) -> Option<LinkConfig> {
        self.link_cfg.borrow().clone()
    }
}

fn failed_view(error: &str, env: &dyn Env, root: &Path) -> View {
    View {
        state: "failed",
        error: Some(error.to_string()),
        paired: None,
        link: None,
        connection: ConnectionView::default(),
        clock_synced: env.clock_synced(),
        control_on: false,
        groups: Vec::new(),
        opening_per_h: 0,
        car_codes: CarCodesView { required: false, slots: Vec::new(), max: sentryusb_carlink::carcode::MAX_SLOTS },
        verbs: core::supported_verbs(&verbs::CarFacts::default()),
        drops: DropsView::default(),
        log: LogHeadView::default(),
        vin_configured: false,
        relock_s: sentryusb_carlink::state::RELOCK_DEFAULT_S,
        sentry_hold: sidefx::hold_state(root).map(|since_ms| SentryHoldView { since_ms }),
        busy: None,
        relock_watches: 0,
    }
}

/// The link's view of the service.
struct HostRef(&'static Service);

impl Host for HostRef {
    fn begin_connection(&self) -> Result<ConnectPlan, String> {
        self.0.with_core(|c, _| c.begin_connection())
    }

    fn subscribed(&self, epoch: u64) -> Result<Option<Vec<u8>>, String> {
        let first = self.0.with_core(|c, e| c.subscribed(epoch, e))?;
        // I.2, answers Q46/Q59: every new connection re-publishes the results
        // the broker never acknowledged (after the first status).
        if let Ok(outs) = self.0.with_core(|c, _| c.republish()) {
            self.0.dispatch(outs);
        }
        Ok(first)
    }

    fn mono_ms(&self) -> Option<u64> {
        Some(self.0.env.mono_ms())
    }

    fn handle_req(&self, payload: Vec<u8>) -> Result<(), String> {
        let outs = self.0.with_core(|c, e| c.handle_req(&payload, e))?;
        self.0.dispatch(outs);
        Ok(())
    }

    fn first_status_acked(&self, epoch: u64) {
        if let Err(e) = self.0.with_core(|c, _| c.first_status_acked(epoch)) {
            tracing::warn!("Sentry Mate control: could not save the connection id: {e}");
        }
    }

    fn res_acked(&self, ack: String) {
        let _ = self.0.with_core(|c, _| {
            c.res_acked(&ack);
            Ok(())
        });
    }

    fn event(&self, ev: LinkEvent) {
        let _ = self.0.events.send(ev);
    }
}

/// Status timing, drop summaries and the paced log-sync (design P2.6).
async fn service_loop(svc: &'static Service, mut events: mpsc::UnboundedReceiver<LinkEvent>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut drops = tokio::time::interval_at(tokio::time::Instant::now() + DROP_FLUSH, DROP_FLUSH);
    let mut last_enrol_check = tokio::time::Instant::now();
    loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { return };
                let _ = tokio::task::spawn_blocking(move || svc.on_event(ev)).await;
            }
            _ = tick.tick() => {
                let _ = tokio::task::spawn_blocking(move || {
                    svc.retry_open();
                    svc.hold_tick();
                    svc.status_tick();
                    svc.log_sync_step();
                }).await;
                // An expired enrolment's secret is dropped from memory (both
                // clocks are monotonic).
                if last_enrol_check.elapsed() >= Duration::from_secs(30) {
                    last_enrol_check = tokio::time::Instant::now();
                    svc.expire_enrol();
                }
            }
            _ = svc.poke.notified() => {
                let _ = tokio::task::spawn_blocking(move || svc.status_tick()).await;
            }
            _ = drops.tick() => {
                let _ = tokio::task::spawn_blocking(move || svc.flush_drops()).await;
            }
        }
    }
}

/// The executor's side effects, on the service.
struct ServiceFx(&'static Service);

impl SideFx for ServiceFx {
    fn before_first_send(&self, job: &Job) -> Result<(), String> {
        let verb = job.resolved.row.verb;
        // SPEC-Q98: the relock watch's record is saved before the unlock (or
        // remote-start) is sent, so a restart cannot lose the relock.
        if let Some(kind) = WatchKind::of_verb(verb) {
            sidefx::write_watch_record(&self.0.root, kind, job.head.id.as_str(), self.0.env.now_ms(), None)
                .map_err(|e| format!("could not save the relock watch: {e}"))?;
        }
        if verb != "sentry-off" {
            return Ok(());
        }
        // P3.5: after the gate passed and before the first send, so keep-awake
        // cannot turn Sentry back on between the send and the reply. SPEC-Q91:
        // without the hold, nothing is sent.
        sidefx::write_hold(&self.0.root, job.head.id.as_str(), self.0.env.now_ms())
            .map_err(|e| format!("could not write the Sentry hold: {e}"))?;
        sentryusb_tesla_ble::command::release_sentry_hold_at(&self.0.keep_awake_flag);
        Ok(())
    }

    fn observed(&self, r: &Observed<'_>) {
        let cache = lock(&self.0.core).as_ref().ok().map(|c| c.cache());
        if let Some(cache) = cache {
            cache.lock().unwrap_or_else(|e| e.into_inner()).observe(r);
        }
        if let Observed::Drive { drive, .. } = r
            && sidefx::left_park(drive.shift)
        {
            self.0.clear_hold("the car left Park");
        }
    }
}
