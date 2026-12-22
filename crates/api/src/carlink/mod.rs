//! Sentry Mate car control on the Pi (`docs/car-control-pi-design.md`).
//! Piece 2: the link to Sentry Mate's broker, the signed status, the system
//! verbs (`ping`, `cancel`, `log-sync`, `log-push-now`, `rotate-key`), the D.8 log and the
//! local pages' operations. Piece 3: the car verbs, run one at a time by the
//! serial executor (`exec`) over a BLE lease (`port`), with the Park gate on
//! fresh reads before every send, and the I.6 side effects (`sidefx`): the
//! auto-relock, the remote-start re-lock and the Sentry hold. The Sentry USB's
//! logs go to Sentry Mate over HTTPS while paired (`pilogs`,
//! `docs/sentry-usb-logs.md`).
//!
//! Off by default: nothing connects until the owner pairs on the Pi's own
//! page, and the master switch "Accept commands from Sentry Mate" and every
//! group start off. Keys are exchanged only on that page, never over MQTT.

pub(crate) mod core;
pub(crate) mod env;
pub(crate) mod exec;
pub(crate) mod heat;
pub(crate) mod link;
pub(crate) mod pilogs;
pub(crate) mod port;
pub(crate) mod qr;
pub mod routes;
pub(crate) mod sched;
pub(crate) mod sidefx;
pub(crate) mod ui;
pub(crate) mod verbs;
pub(crate) mod warmup;

#[cfg(test)]
pub(crate) mod sim;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_exec;
#[cfg(test)]
mod tests_sched;
#[cfg(test)]
mod tests_v12;
#[cfg(test)]
mod tests_state;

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

/// The Sentry hold for the Dashboard: Some while it is set, with its start
/// when known. A look at one file.
pub(crate) fn sentry_hold() -> Option<Option<u64>> {
    sidefx::hold_state(&state_root())
}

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
    /// The pushes [`Self::tell_not_locked`] sent.
    #[cfg(test)]
    pub(crate) told: Mutex<Vec<String>>,
    /// Piece 4: the schedule store and its publishing.
    pub(crate) sched: Arc<sched::SchedStore>,
    sched_pub: Mutex<SchedPub>,
    warm_since: warmup::Since,
    #[cfg(test)]
    pub(crate) fake_sources: Arc<sched::FakeSources>,
    /// The warm-up the test verbs and `cancel` act on (P4.10).
    warm: Arc<dyn warmup::WarmupCtl>,
    #[cfg(test)]
    pub(crate) fake_warm: Arc<warmup::FakeWarm>,
    /// Tests: queued Pi-only edits wait until the test runs the applier.
    #[cfg(test)]
    pub(crate) hold_applier: std::sync::atomic::AtomicBool,
    /// Tests: appliers running now (an edit's final is published after the
    /// queue already reads empty, so settling waits for these too).
    #[cfg(test)]
    applying: std::sync::atomic::AtomicUsize,
}

/// When `sched` was last published, and what is owed (P4.6).
#[derive(Debug, Default)]
struct SchedPub {
    /// A new `ver`, a re-read or a sharing change since the last publish.
    dirty: bool,
    /// The last publish (mono ms).
    last_mono: Option<u64>,
    /// The connection the last publish went out on.
    epoch: Option<u64>,
    /// The zone, polled every 60 s (mono ms of the last poll).
    tz: Option<String>,
    tz_polled: Option<u64>,
    /// A build that failed is logged at most once a minute.
    last_fail_log: Option<u64>,
}

/// The coalescing gap of `sched` publishes, and the heartbeat (P4.6).
const SCHED_GAP_MS: u64 = 2_000;
const SCHED_HEARTBEAT_MS: u64 = 15 * 60_000;
const TZ_POLL_MS: u64 = 60_000;

/// The schedule store, while the service runs (the runners record their
/// changes through it; in `--dev` it is absent and the next start reconciles).
pub(crate) fn sched_store() -> Option<&'static sched::SchedStore> {
    service().map(|s| &*s.sched)
}

/// The schedule store's sync state for the Pi's pages, with the reason it is
/// not shared (P4.12).
pub(crate) fn sched_view() -> Option<sched::SyncView> {
    service().map(Service::sched_view)
}

/// The Pi's wall clock in ms (the service's, when it runs).
pub(crate) fn wall_ms() -> u64 {
    match service() {
        Some(s) => s.env.now_ms(),
        None => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
    }
}

/// The store's hooks: a new `ver` is logged (while paired) and published.
struct SchedHooks(&'static Service);

impl sched::Hooks for SchedHooks {
    fn changed(&self, c: &sched::Change) {
        // `ver` 0: a car re-read with no change, which still makes a new `n`.
        if c.ver > 0 {
            match self.0.with_core(|core, _| core.log_sched(c.ver, c.origin, &c.items_changed, c.at_ms)) {
                Ok(outs) => self.0.dispatch(outs),
                Err(e) => tracing::warn!("Sentry Mate control: could not log schedule version {}: {e}", c.ver),
            }
        }
        lock(&self.0.sched_pub).dirty = true;
    }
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
    svc.sched.set_hooks(Box::new(SchedHooks(svc)));
    svc.resume_watches();
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    tokio::spawn(link::run(svc.link_cfg.subscribe(), host, svc.outbox.clone(), Timing::default()));
    tokio::spawn(service_loop(svc, events));
    // docs/sentry-usb-logs.md: the logs go to Sentry Mate while paired (idle otherwise).
    pilogs::start(state_root());
    // P4.5: the car's schedule lists are re-read while it is awake.
    tokio::spawn(crate::schedules::reread_loop());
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
        #[cfg(test)]
        let fake_sources = sched::FakeSources::new();
        #[cfg(test)]
        let sources: Arc<dyn sched::PiSources> = fake_sources.clone();
        #[cfg(not(test))]
        let sources: Arc<dyn sched::PiSources> = Arc::new(sched::ProdSources);
        let store = Arc::new(sched::SchedStore::open(root, env.now_ms(), sources, Arc::new(Mutex::new(sched::SchedInfo::default()))));
        #[cfg(test)]
        let fake_warm = Arc::new(warmup::FakeWarm::default());
        #[cfg(test)]
        let warm: Arc<dyn warmup::WarmupCtl> = fake_warm.clone();
        #[cfg(not(test))]
        let warm: Arc<dyn warmup::WarmupCtl> = Arc::new(warmup::ProdWarm);
        let mut core = core;
        match core.as_mut() {
            Ok(c) => {
                c.set_sched_info(store.info());
                c.set_warm(Arc::clone(&warm));
            }
            // D.3's failed state can outlive a restart: the state of a paired
            // Pi that does not open here is that state again (the same reopen
            // every 60 s ends it), so heating starts stay blocked. A Pi that is
            // not paired has no command behind the failure: nothing is blocked.
            Err(_) if root.join(sentryusb_carlink::state::PAIRING).exists() => {
                warm.block_starts(true);
                warm.end_sm_tests(None);
            }
            Err(_) => {}
        }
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
            #[cfg(test)]
            told: Mutex::default(),
            sched: store,
            sched_pub: Mutex::new(SchedPub::default()),
            warm_since: warmup::Since::default(),
            #[cfg(test)]
            fake_sources,
            warm,
            #[cfg(test)]
            fake_warm,
            #[cfg(test)]
            hold_applier: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            applying: std::sync::atomic::AtomicUsize::new(0),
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
        svc.sched.set_hooks(Box::new(SchedHooks(svc)));
        svc.resume_watches();
        svc
    }

    /// The store's view plus the core's part of the sharing rule. The core
    /// lock is released before the store's is taken.
    pub(crate) fn sched_view(&self) -> sched::SyncView {
        let blocker = match &*lock(&self.core) {
            Ok(core) => core.sharing_blocker(),
            Err(_) => Some("control_off"),
        };
        let mut v = self.sched.view();
        v.paired = blocker != Some("unpaired");
        v.not_shared = if v.shared { None } else { blocker.or(if v.tz_unknown { Some("tz_unknown") } else { None }) };
        v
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
                // D.3: no heating start of any kind while the service is in
                // this state, and a test run Sentry Mate started ends. The
                // stops of heating the Pi started still go out. Switched under
                // the core's lock, like the state: a reopen at the same moment
                // cannot leave the starts blocked (or allowed) for good. The
                // same goes for the link: a reopen's link is never switched
                // off by the failure before it.
                self.warm.block_starts(true);
                self.stop(&StopScope::All);
                self.link_cfg.send_replace(None);
                self.outbox.clear();
                // Last (it waits for the disk), and still under the lock, as
                // the core's own calls are: a test accepted after a reopen is
                // not ended.
                self.warm.end_sm_tests(None);
                drop(g);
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
                Out::Sched(bytes) => self.outbox.push(Msg::new(Topic::Sched, bytes)),
                Out::SchedQueued => self.start_applier(),
                Out::LogPushNow => pilogs::push_now(),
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
                    sched: None,
                };
                self.job_done(&job, r);
            }
        }
    }

    async fn run_job(&'static self, job: Job) {
        let fx = ServiceFx(self, self.cache());
        // The two test verbs wait for what is on its way, and for the shared
        // manual turn, before they take the BLE (S.3, v1.3.2).
        let r = if matches!(job.resolved.row.verb, "warmup-test-start" | "warmup-test-stop") {
            exec::run_warmup(&job, &*self.port, &*self.env, &job.cancel, &fx, &self.ble).await
        } else {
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
            // I.6, answer Q90: an unlock that ended `done`, or that may have
            // run (a written try with no usable answer), starts its watch, also
            // when a cancel arrived first (a cancel never prevents one).
            "unlock" if done || r.may_have_run => {
                let window = self.with_core(|c, _| Ok(c.relock_s())).unwrap_or(sentryusb_carlink::state::RELOCK_DEFAULT_S);
                self.start_watch(job.head.id, WatchKind::Unlock, u64::from(window) * 1000, None, saved);
            }
            // I.6, answer Q96: a remote-start the car ran, or may have run,
            // always gets its re-lock (master off and unpair still keep it from
            // starting).
            "remote-start" if done || r.may_have_run => {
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
        // S.3 step 3: a car-item S verb's `sched` goes out before its final
        // (a refusal's car version too).
        if matches!(verb, "sched-add" | "sched-edit" | "sched-delete") {
            self.publish_sched();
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
            fx: Arc::new(ServiceFx(me, me.cache())),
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
                    if let Some((ResStatus::Failed, code, _)) = r {
                        me.tell_not_locked(kind, code);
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
        // With control off the owner turned it off on the page, which warned.
        if self.with_core(|c, _| Ok(c.master_on())).unwrap_or(true) {
            self.tell_not_locked(kind, "restart");
        }
        if let Ok(outs) = self.with_core(|c, e| c.relock_dropped_at_restart(id, kind.why(), e)) {
            self.changed(outs);
        }
    }

    /// One push for a watch that ended without locking the car. On its own
    /// task; the car is not contacted. Dropped by master off or an unpair,
    /// nothing is sent: those dialogs warn the owner.
    fn tell_not_locked(&self, kind: WatchKind, why: &str) {
        let text = sidefx::relock_notice(kind, why);
        #[cfg(test)]
        lock(&self.told).push(text.clone());
        crate::notifications::push_soon("car_unlocked", text);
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

    #[cfg(test)]
    pub(crate) fn sched_queue_len(&self) -> usize {
        self.with_core(|c, _| Ok(c.sched_queue_len())).unwrap_or(0) + self.applying.load(std::sync::atomic::Ordering::SeqCst)
    }

    // ------------------------------------------------------------ schedules (piece 4)

    /// Run the schedule-store queue's applier (off the caller's task when a
    /// runtime is there; it never holds the core's lock while applying).
    fn start_applier(&self) {
        #[cfg(test)]
        if self.hold_applier.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        #[cfg(test)]
        self.applying.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match (self.me.get().copied(), tokio::runtime::Handle::try_current()) {
            (Some(me), Ok(h)) => {
                h.spawn_blocking(move || {
                    me.apply_queue();
                    #[cfg(test)]
                    me.applying.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                });
            }
            _ => {
                self.apply_queue();
                #[cfg(test)]
                self.applying.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// S.3 step 1, in FIFO order: an entry past its deadline is `expired`
    /// with nothing written; otherwise, under the store's lock, the conflict
    /// rule, the broker precondition, the data file, the new `ver` with
    /// `origin:"sm"` and its `sched` log entry; then `sched` is published and
    /// the final (with `sched:{ver, item}` and its `cmd` entry) follows.
    pub(crate) fn apply_queue(&self) {
        use sentryusb_carlink::payload::ResSched;
        loop {
            let Ok(Some(job)) = self.with_core(|c, _| Ok(c.sched_next())) else { return };
            let now = self.env.now_ms();
            let (status, code, msg, res_sched): (ResStatus, &str, Option<String>, Option<ResSched>) = if now > job.deadline_ms {
                (ResStatus::Expired, "expired", None, None)
            } else {
                match sentryusb_carlink::registry::sched_args(job.resolved.row.verb, &job.args) {
                    Some(Ok(args)) => match self.sched.sm_apply(&args, now) {
                        Ok((item, ver)) => (ResStatus::Done, "ok", None, Some(ResSched { ver, item, read_back_failed: false })),
                        Err(sched::SmRefusal::Conflict { ver, item }) => {
                            (ResStatus::Refused, "changed_on_pi", None, Some(ResSched { ver, item, read_back_failed: false }))
                        }
                        Err(sched::SmRefusal::BadArgs) => {
                            (ResStatus::Refused, "bad_args", Some("base_version is above the Pi's list version".into()), None)
                        }
                        Err(sched::SmRefusal::Precondition(m)) => (ResStatus::Refused, "precondition", Some(m.into()), None),
                        Err(sched::SmRefusal::Failed(m)) => {
                            tracing::warn!("Sentry Mate control: a schedule edit was not applied: {m}");
                            (ResStatus::Failed, "internal", Some("the Pi could not save the change".into()), None)
                        }
                    },
                    _ => (ResStatus::Failed, "internal", Some("could not read the schedule command".into()), None),
                }
            };
            if status == ResStatus::Done {
                // S.3 step 3: `sched` before the final.
                self.publish_sched();
            }
            match self.with_core(|c, e| c.finish_sched(&job, status, code, msg.as_deref(), res_sched, e)) {
                Ok(outs) => self.changed(outs),
                Err(e) => tracing::warn!("Sentry Mate control: a schedule edit's final failed: {e}"),
            }
        }
    }

    /// Every second: the zone (polled every 60 s), the sharing rule, the Pi
    /// items (I.9 reconcile), the warm-up's live state, and a `sched` publish
    /// when one is due: a change (at most one per 2 s, always the latest
    /// state), a new connection, or the 15-min heartbeat.
    pub(crate) fn sched_tick(&self) {
        let Some(epoch) = self.sched_refresh() else { return };
        // S.2 v1.3 (Q108): a change of `pi_invalid` alone is published too
        // (same `ver`, new `n`), coalesced like any change.
        if self.sched.pi_invalid_changed() {
            lock(&self.sched_pub).dirty = true;
        }
        let mono = self.env.mono_ms();
        let due = {
            let p = lock(&self.sched_pub);
            let since = p.last_mono.map(|l| mono.saturating_sub(l));
            p.epoch != Some(epoch)
                || (p.dirty && since.is_none_or(|s| s >= SCHED_GAP_MS))
                || since.is_some_and(|s| s >= SCHED_HEARTBEAT_MS)
        };
        if due {
            lock(&self.sched_pub).epoch = Some(epoch);
            self.publish_sched();
        }
    }

    /// The zone (polled every 60 s), the sharing rule, the I.9 reconcile and
    /// the warm-up's live state. The connection's epoch when connected.
    fn sched_refresh(&self) -> Option<u64> {
        let now = self.env.now_ms();
        let mono = self.env.mono_ms();
        let tz = {
            let mut p = lock(&self.sched_pub);
            if p.tz_polled.is_none_or(|t| mono.saturating_sub(t) >= TZ_POLL_MS) {
                p.tz_polled = Some(mono);
                p.tz = self.sched.sources().tz();
            }
            p.tz.clone()
        };
        let Ok((paired, on, epoch)) = self.with_core(|c, _| Ok((c.is_paired(), c.sharing_on(), c.current_epoch()))) else { return None };
        self.sched.set_sharing(paired && on && tz.is_some(), tz, now);
        self.sched.reconcile_pi(now);
        let w = warmup::live(&self.warm_since, now);
        lock(&self.sched.info()).warmup = Some(w);
        epoch
    }

    /// Build, seal and queue the next `sched` now (not coalesced: also the
    /// publish an S command needs before its final, S.3 step 3). Nothing while
    /// unpaired or not connected (the next connection publishes).
    pub(crate) fn publish_sched(&self) {
        self.sched_refresh();
        let now = self.env.now_ms();
        let mono = self.env.mono_ms();
        let Ok((ident, up)) = self.with_core(|c, _| Ok((c.sched_ident(), c.current_epoch().is_some()))) else { return };
        let (Some(ident), true) = (ident, up) else { return };
        let built = self.sched.build(&ident, now).map_err(|e| e.0).and_then(|s| self.with_core(|c, _| c.seal_sched(&s)));
        let mut p = lock(&self.sched_pub);
        match built {
            Ok(Some(out)) => {
                p.dirty = false;
                p.last_mono = Some(mono);
                drop(p);
                self.dispatch(vec![out]);
                // `sched_ver` changed: a status soon.
                self.poke.notify_one();
            }
            Ok(None) => {}
            Err(e) => {
                // Never published; the last good one stays retained.
                if p.last_fail_log.is_none_or(|t| mono.saturating_sub(t) >= 60_000) {
                    p.last_fail_log = Some(mono);
                    tracing::warn!("Sentry Mate control: the schedule list was not published: {e}");
                }
            }
        }
    }

    /// After a change on the page: a status soon (the 2 s spacing applies).
    fn changed(&self, outs: Vec<Out>) {
        self.dispatch(outs);
        self.poke.notify_one();
    }

    // ------------------------------------------------------------ periodic work

    /// The status cache of the pairing (None when the service is stopped).
    fn cache(&self) -> Option<Arc<Mutex<sidefx::CarCache>>> {
        lock(&self.core).as_ref().ok().map(|c| c.cache())
    }

    /// Before a status is built: take the telemetry daemon's readings. Its
    /// file and the BLE key's VIN are read without the core's lock.
    fn refresh_readings(&self) {
        if !self.with_core(|c, _| Ok(c.is_paired())).unwrap_or(false) {
            return;
        }
        let (readings, vin, mono) = (self.env.readings(), self.env.vin(), self.env.mono_ms());
        let _ = self.with_core(|c, _| {
            c.take_readings(readings.as_ref(), vin.as_deref(), mono);
            Ok(())
        });
    }

    fn status_tick(&self) {
        self.refresh_readings();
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
                pilogs::link_up();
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
            Ok((mut core, outs)) => {
                tracing::info!("Sentry Mate control: its state opened again");
                core.set_sched_info(self.sched.info());
                core.set_warm(Arc::clone(&self.warm));
                let cfg = core.link_config();
                *g = Ok(core);
                self.warm.block_starts(false);
                // Under the core's lock too: a new failure right after this
                // switches the link off after it was switched on, not before.
                self.outbox.clear();
                *lock(&self.log_job) = None;
                self.link_cfg.send_replace(cfg);
                drop(g);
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
        let v = match g.as_ref() {
            Ok(core) => core.view(&*self.env),
            Err(e) => failed_view(e, &*self.env, &self.root),
        };
        drop(g);
        self.with_connection(v)
    }

    /// The core's view plus the link's part.
    fn with_connection(&self, mut v: View) -> View {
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
        // I.9/Q31: a new pairing starts the schedule counters over, before
        // its first status.
        if r.is_ok() {
            self.sched.reset_counters(self.env.now_ms());
            lock(&self.sched_pub).epoch = None;
        }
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
        if r.is_ok() {
            self.sched.reset_counters(self.env.now_ms());
            lock(&self.sched_pub).epoch = None;
        }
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
                core.set_sched_info(self.sched.info());
                core.set_warm(Arc::clone(&self.warm));
                self.sched.reset_counters(self.env.now_ms());
                let noted = core.note_reset(&*self.env);
                let cfg = core.link_config();
                *g = Ok(core);
                self.warm.block_starts(false);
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
        // The answer is made under the same lock: its revision is this
        // change's own, never that of a newer change the page has not seen.
        let (outs, v) = self.ui(|c, e| {
            c.check_settings_rev(&req)?;
            let was = c.settings_rev();
            let outs = c.set_settings(&req, e)?;
            Ok((outs, View { settings_rev_was: Some(was), ..c.view(e) }))
        })?;
        self.changed(outs);
        Ok(self.with_connection(v))
    }

    /// [`Service::set_settings`] as a page that shows the current state sends it.
    #[cfg(test)]
    pub(crate) fn set_settings_now(&self, req: SettingsUpdate) -> Result<View, UiError> {
        self.set_settings(SettingsUpdate { settings_rev: self.view().settings_rev, ..req })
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

    /// The BLE mutex every API-side lease user holds (P3.6, P4.11).
    pub(crate) fn ble_mutex(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.ble)
    }

    #[cfg(test)]
    pub(crate) fn outbox(&self) -> &Arc<Outbox> {
        &self.outbox
    }

    /// The log uploader's target, while paired (see `Core::pilogs_target`).
    pub(crate) fn pilogs_target(&self) -> Option<pilogs::Target> {
        lock(&self.core).as_ref().ok()?.pilogs_target()
    }

    /// An upload's envelope line, signed by the pairing's Pi key.
    pub(crate) fn pilogs_seal(&self, owner: &pilogs::book::Owner, payload: &[u8]) -> Option<Vec<u8>> {
        lock(&self.core).as_ref().ok()?.pilogs_seal(owner, payload)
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
        limits: LimitsView::default(),
        car_codes: CarCodesView { required: false, slots: Vec::new(), max: sentryusb_carlink::carcode::MAX_SLOTS },
        verbs: core::supported_verbs(&verbs::CarFacts::default()),
        drops: DropsView::default(),
        log: LogHeadView::default(),
        vin_configured: false,
        relock_s: sentryusb_carlink::state::RELOCK_DEFAULT_S,
        sentry_hold: sidefx::hold_state(root).map(|since_ms| SentryHoldView { since_ms }),
        busy: None,
        relock_watches: 0,
        settings_rev: None,
        settings_rev_was: None,
    }
}

/// The link's view of the service.
struct HostRef(&'static Service);

impl Host for HostRef {
    fn begin_connection(&self) -> Result<ConnectPlan, String> {
        self.0.with_core(|c, _| c.begin_connection())
    }

    fn subscribed(&self, epoch: u64) -> Result<Option<Vec<u8>>, String> {
        self.0.refresh_readings();
        let first = self.0.with_core(|c, e| c.subscribed(epoch, e))?;
        // I.2, answers Q46/Q59: every new connection re-publishes the results
        // the broker never acknowledged (after the first status).
        if let Ok(outs) = self.0.with_core(|c, _| c.republish()) {
            self.0.dispatch(outs);
        }
        // P4.6: the schedule list goes out on every connection, right after
        // the first status (which the link sends first, directly).
        lock(&self.0.sched_pub).epoch = Some(epoch);
        self.0.publish_sched();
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
                    svc.sched_tick();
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

/// The executor's side effects, on the service, and the status cache as it was
/// when the command or watch began: after an unpair or a VIN change the core has
/// a new one, so a read still out cannot put the old car's values into it.
struct ServiceFx(&'static Service, Option<Arc<Mutex<sidefx::CarCache>>>);

impl SideFx for ServiceFx {
    fn sched(&self) -> Option<&sched::SchedStore> {
        Some(&self.0.sched)
    }

    fn warm(&self) -> Option<&dyn warmup::WarmupCtl> {
        Some(&*self.0.warm)
    }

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
        if let Some(cache) = &self.1 {
            let now = self.0.env.mono_ms();
            lock(cache).observe(r, now);
        }
        if let Observed::Drive { drive, .. } = r
            && sidefx::left_park(drive.shift)
        {
            self.0.clear_hold("the car left Park");
        }
    }
}
