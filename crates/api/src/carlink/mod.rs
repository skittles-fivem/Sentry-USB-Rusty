//! Sentry Mate car control on the Pi, piece 2 (`docs/car-control-pi-design.md`
//! P2): the link to Sentry Mate's broker, the signed status, the system verbs
//! (`ping`, `cancel`, `log-sync`, `rotate-key`), the D.8 log and the local
//! pages' operations. Car verbs are not executed by this build: they are
//! refused `unknown_verb` (I.3) and are not in the status `verbs` list.
//!
//! Off by default: nothing connects until the owner pairs on the Pi's own
//! page, and the master switch "Accept commands from Sentry Mate" and every
//! group start off. Keys are exchanged only on that page, never over MQTT.

pub(crate) mod core;
pub(crate) mod env;
pub(crate) mod link;
pub(crate) mod qr;
pub mod routes;
pub(crate) mod ui;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use sentryusb_carlink::envelope::Topic;
use tokio::sync::{Notify, mpsc, watch};

use self::core::{ConnectPlan, Core, CoreError, EnrolDraft, LinkConfig, Out};
use self::env::{Env, RealEnv};
use self::link::{Host, LinkEvent, Msg, Outbox, Timing};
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
    let (svc, events) = Service::new(&state_root(), Arc::new(RealEnv::new()));
    let svc: &'static Service = Box::leak(Box::new(svc));
    if SERVICE.set(svc).is_err() {
        return;
    }
    let host: Arc<dyn Host> = Arc::new(HostRef(svc));
    tokio::spawn(link::run(svc.link_cfg.subscribe(), host, svc.outbox.clone(), Timing::default()));
    tokio::spawn(service_loop(svc, events));
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Service {
    fn new(root: &Path, env: Arc<dyn Env>) -> (Service, mpsc::UnboundedReceiver<LinkEvent>) {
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
        };
        svc.dispatch(outs);
        (svc, rx)
    }

    /// A service on `root` with no tasks (tests, and the route tests of step B).
    #[cfg(test)]
    pub(crate) fn for_tests(root: &Path, env: Arc<dyn Env>) -> &'static Service {
        Box::leak(Box::new(Service::new(root, env).0))
    }

    /// Run `f` on the core. A fatal core error stops the service (link off).
    fn with_core<R>(&self, f: impl FnOnce(&mut Core, &dyn Env) -> Result<R, CoreError>) -> Result<R, String> {
        let mut g = lock(&self.core);
        let core = g.as_mut().map_err(|e| e.clone())?;
        match f(core, &*self.env) {
            Ok(r) => Ok(r),
            Err(e) if e.fatal => {
                tracing::error!("Sentry Mate control stopped: {}", e.msg);
                *g = Err(format!("Car control stopped: {}", e.msg));
                drop(g);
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
                Out::Final { id, bytes, dup } => {
                    self.outbox.push(Msg { dup, ack: Some(id.as_str().to_string()), ..Msg::new(Topic::Res, bytes) })
                }
                Out::Log(bytes) => self.outbox.push(Msg::new(Topic::Log, bytes)),
                Out::Status { epoch, bytes } => self.outbox.push(Msg { epoch: Some(epoch), ..Msg::new(Topic::Status, bytes) }),
                // SPEC-Q51: a newer log-sync replaces the batches still owed.
                Out::LogSync { from_n, upto_n } => *lock(&self.log_job) = Some((from_n, upto_n)),
            }
        }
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
            Err(e) => failed_view(e, &*self.env),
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

fn failed_view(error: &str, env: &dyn Env) -> View {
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
        verbs: core::supported_verbs(),
        drops: DropsView::default(),
        log: LogHeadView::default(),
        vin_configured: false,
    }
}

/// The link's view of the service.
struct HostRef(&'static Service);

impl Host for HostRef {
    fn begin_connection(&self) -> Result<ConnectPlan, String> {
        self.0.with_core(|c, _| c.begin_connection())
    }

    fn subscribed(&self, epoch: u64) -> Result<Option<Vec<u8>>, String> {
        self.0.with_core(|c, e| c.subscribed(epoch, e))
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
