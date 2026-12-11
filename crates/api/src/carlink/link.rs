//! The car-control MQTT link (design P2.5): one MQTT 3.1.1 connection to
//! Sentry Mate's broker, separate from the telemetry subscriber.
//!
//! - CONNECT: client id `smpi-<car>`, clean session, keepalive 30 s, a will
//!   signed for this connection on `…/will` (QoS 0, retain 0) (I.2, C.1).
//! - SUBSCRIBE `…/req` at QoS 1 and nothing else; SUBACK must grant QoS 1.
//! - Inbound: one request at a time; PUBACK only once the host saved its
//!   receipt (SPEC-Q47). Outbound: QoS 1, at most 16 in flight; only `sched`
//!   is retained (C.1, S.2).
//! - A PUBACK missing for 30 s closes the connection; unacknowledged `res` and
//!   `log` messages are sent again on the next connection with DUP = 1,
//!   statuses are not (SPEC-Q46).
//! - Reconnect 1, 2, 4 … 60 s plus 0–20 % jitter; back to 1 s after a
//!   connection that stayed subscribed for 60 s.
//! - Every write is bounded by the PUBACK limit: a write that cannot finish
//!   (a half-open uplink) closes the connection instead of stalling the loop.
//! - Sending order: `res` first, then `status`, then `log`; at most one `log`
//!   in flight, so a `log-sync` never holds up an answer or a status. A status
//!   that waited longer than [`STATUS_STALE`] is not sent: the host signs a
//!   fresh one (its `pi_ms` is the time it goes out, D.4).
//! - `conn` becomes the next `prev_conn` only once the broker acknowledged
//!   that connection's first status (SPEC-Q57).
//!
//! Never logged: the password, the will, envelope bytes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sentryusb_carlink::envelope::Topic;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::core::{ConnectPlan, LinkConfig};
use crate::mqtt_wire::{self as wire, Packet, Stream, Verify, Will};

/// Inbound packets above this close the connection.
const MAX_PACKET: usize = 64 * 1024;
pub(crate) const KEEPALIVE_SECS: u16 = 30;
/// At most this many PUBLISHes waiting for their PUBACK.
pub(crate) const MAX_IN_FLIGHT: usize = 16;
/// The outbox bound (SPEC-Q46).
pub(crate) const OUTBOX_MAX_MSGS: usize = 64;
pub(crate) const OUTBOX_MAX_BYTES: usize = 512 * 1024;
const SUBSCRIBE_ID: u16 = 1;
/// At most this many `log` messages wait for their PUBACK.
pub(crate) const MAX_LOG_IN_FLIGHT: usize = 1;
/// A status older than this when its turn comes is signed again.
pub(crate) const STATUS_STALE: Duration = Duration::from_secs(1);

/// The link's clocks; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// TCP connect, TLS handshake and CONNACK/SUBACK, each.
    pub connect: Duration,
    pub ping_every: Duration,
    /// Nothing from the broker for this long closes the connection.
    pub silent: Duration,
    /// A PUBACK missing for this long closes the connection.
    pub puback: Duration,
    /// The host's handling of one request.
    pub handle: Duration,
    pub healthy_after: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// The housekeeping tick (pings, PUBACK and silence checks).
    pub tick: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            connect: Duration::from_secs(15),
            ping_every: Duration::from_secs(25),
            silent: Duration::from_secs(75),
            puback: Duration::from_secs(30),
            handle: Duration::from_secs(10),
            healthy_after: Duration::from_secs(60),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            tick: Duration::from_secs(1),
        }
    }
}

/// When a message's PUBLISH was written, on the service's monotonic clock
/// (`Env::mono_ms`): the `accepted` of a car verb, whose GVD.Drive read must
/// start strictly after it was published (E.2, answer Q37).
#[derive(Debug, Default)]
pub(crate) struct SentMark(std::sync::atomic::AtomicU64);

impl SentMark {
    pub(crate) fn new() -> Arc<SentMark> {
        Arc::new(SentMark::default())
    }
    /// The first write counts (a re-send after a reconnect does not move it).
    pub(crate) fn mark(&self, mono_ms: u64) {
        let _ = self.0.compare_exchange(0, mono_ms.max(1), std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn get(&self) -> Option<u64> {
        Some(self.0.load(std::sync::atomic::Ordering::SeqCst)).filter(|v| *v != 0)
    }
}

impl PartialEq for SentMark {
    fn eq(&self, o: &SentMark) -> bool {
        self.get() == o.get()
    }
}
impl Eq for SentMark {}

/// One message for the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Msg {
    pub t: Topic,
    pub bytes: Vec<u8>,
    /// For a status: the connection it was signed for.
    pub epoch: Option<u64>,
    /// Sent before on a connection that ended without its PUBACK.
    pub dup: bool,
    /// Handed back to the host on PUBACK (the id of a cached final, so its
    /// "not yet acknowledged" mark can go).
    pub ack: Option<String>,
    /// Marked once the PUBLISH was written.
    pub sent: Option<Arc<SentMark>>,
}

impl Msg {
    pub(crate) fn new(t: Topic, bytes: Vec<u8>) -> Msg {
        Msg { t, bytes, epoch: None, dup: false, ack: None, sent: None }
    }
}

#[derive(Default)]
struct OutboxInner {
    /// Each message with the time it was queued.
    q: VecDeque<(Msg, Instant)>,
    bytes: usize,
    dropped: u64,
    /// Bumped by `clear`: messages taken out before it are not put back.
    generation: u64,
}

impl OutboxInner {
    /// Over the bound: drop the oldest `log` first (SM can `log-sync`), then
    /// the oldest `res`, then anything else.
    fn enforce(&mut self) {
        while self.q.len() > OUTBOX_MAX_MSGS || self.bytes > OUTBOX_MAX_BYTES {
            let i = [Topic::Log, Topic::Res]
                .iter()
                .find_map(|t| self.q.iter().position(|(m, _)| m.t == *t))
                .unwrap_or(0);
            match self.q.remove(i) {
                Some((m, _)) => {
                    self.bytes -= m.bytes.len();
                    if m.t != Topic::Status {
                        self.dropped += 1;
                    }
                }
                None => break,
            }
        }
    }
}

/// The messages waiting for the link (memory only).
#[derive(Default)]
pub(crate) struct Outbox {
    inner: Mutex<OutboxInner>,
    notify: Notify,
}

impl Outbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, OutboxInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue `m` unless a message with the same `ack` waits already (the
    /// re-publish of unacknowledged results at a new connection, I.2).
    pub(crate) fn push_unless_queued(&self, m: Msg) {
        if m.ack.is_some() && self.lock().q.iter().any(|(q, _)| q.ack == m.ack) {
            return;
        }
        self.push(m);
    }

    pub(crate) fn push(&self, m: Msg) {
        {
            let mut g = self.lock();
            // P4.6: at most one `sched` waits; a newer one replaces it (each
            // carries the whole list).
            if m.t == Topic::Sched {
                if let Some(i) = g.q.iter().position(|(q, _)| q.t == Topic::Sched) {
                    if let Some((old, _)) = g.q.remove(i) {
                        g.bytes -= old.bytes.len();
                    }
                }
            }
            g.bytes += m.bytes.len();
            g.q.push_back((m, Instant::now()));
            g.enforce();
        }
        self.notify.notify_one();
    }

    /// Unacknowledged messages of an ended connection, in their order, ahead
    /// of everything waiting. Those taken out before a `clear` are dropped.
    fn requeue(&self, msgs: Vec<(Msg, u64)>) {
        let mut g = self.lock();
        let current = g.generation;
        for (m, _) in msgs.into_iter().rev().filter(|(_, gen_)| *gen_ == current) {
            g.bytes += m.bytes.len();
            g.q.push_front((m, Instant::now()));
        }
        g.enforce();
    }

    /// The next message to send: the oldest `res` or `sched` (in their
    /// order, so an S command's `sched` leaves before its final, S.3 step 3),
    /// else the oldest status, else (only when `log_ok`) the oldest `log`;
    /// with its queue time.
    fn pop(&self, log_ok: bool) -> Option<(Msg, u64, Instant)> {
        let mut g = self.lock();
        let i = g
            .q
            .iter()
            .position(|(m, _)| matches!(m.t, Topic::Res | Topic::Sched))
            .or_else(|| g.q.iter().position(|(m, _)| m.t == Topic::Status))
            .or_else(|| g.q.iter().position(|(m, _)| m.t == Topic::Log).filter(|_| log_ok))
            .or_else(|| g.q.iter().position(|(m, _)| !matches!(m.t, Topic::Res | Topic::Status | Topic::Log | Topic::Sched)))?;
        let (m, at) = g.q.remove(i)?;
        g.bytes -= m.bytes.len();
        Some((m, g.generation, at))
    }

    #[cfg(test)]
    pub(crate) fn pop_for_tests(&self, log_ok: bool) -> Option<Msg> {
        self.pop(log_ok).map(|(m, ..)| m)
    }

    /// A `log` message is waiting to be sent (the paced `log-sync` waits for it).
    pub(crate) fn has_log_waiting(&self) -> bool {
        self.lock().q.iter().any(|(m, _)| m.t == Topic::Log)
    }

    /// Forget everything waiting (pairing changed, new Pi key, unpair).
    pub(crate) fn clear(&self) {
        let mut g = self.lock();
        g.q.clear();
        g.bytes = 0;
        g.generation += 1;
    }

    pub(crate) fn len(&self) -> usize {
        self.lock().q.len()
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<Msg> {
        self.lock().q.iter().map(|(m, _)| m.clone()).collect()
    }
}

/// What the link reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkEvent {
    /// Not paired (no configuration).
    Off,
    Connecting,
    /// Subscribed on connection `epoch`.
    Up { epoch: u64, broker: String },
    /// The connection ended (or never came up). `retry_in_ms` is None when a
    /// new configuration ended it.
    Down { epoch: Option<u64>, error: Option<String>, retry_in_ms: Option<u64> },
    /// A status of connection `epoch` waited too long and was not sent: sign
    /// a fresh one.
    StatusStale { epoch: u64 },
}

/// The service side of the link. The blocking calls run under `spawn_blocking`.
pub(crate) trait Host: Send + Sync + 'static {
    /// A new connection: its epoch and signed will.
    fn begin_connection(&self) -> Result<ConnectPlan, String>;
    /// The subscription on connection `epoch` was granted: its first status.
    fn subscribed(&self, epoch: u64) -> Result<Option<Vec<u8>>, String>;
    /// One request; its results are in the outbox when this returns `Ok`.
    fn handle_req(&self, payload: Vec<u8>) -> Result<(), String>;
    /// The broker acknowledged the first status of connection `epoch`.
    fn first_status_acked(&self, epoch: u64);
    /// The broker acknowledged the `res` message `ack` (see [`Msg::ack`]).
    fn res_acked(&self, ack: String);
    /// Not blocking.
    fn event(&self, ev: LinkEvent);
    /// The service's monotonic clock, for [`SentMark`] (None: not marked).
    fn mono_ms(&self) -> Option<u64> {
        None
    }
}

struct InFlight {
    id: u16,
    msg: Msg,
    generation: u64,
    sent_at: Instant,
    /// The first status of this connection.
    first_status: bool,
}

enum End {
    Error(String),
    /// A new configuration (or none).
    Changed,
    /// The configuration sender is gone.
    Closed,
}

/// Keep the link to whatever `cfg` names, forever.
pub(crate) async fn run(mut cfg: watch::Receiver<Option<LinkConfig>>, host: Arc<dyn Host>, outbox: Arc<Outbox>, timing: Timing) {
    let mut backoff = Backoff::new(&timing);
    loop {
        let current = cfg.borrow_and_update().clone();
        let Some(current) = current else {
            host.event(LinkEvent::Off);
            if cfg.changed().await.is_err() {
                return;
            }
            backoff.reset();
            continue;
        };
        host.event(LinkEvent::Connecting);
        let mut subscribed_at = None;
        let mut epoch = None;
        let mut in_flight = VecDeque::new();
        let end = session(&current, &mut cfg, &host, &outbox, &timing, &mut subscribed_at, &mut epoch, &mut in_flight).await;
        // SPEC-Q46: unacknowledged res and log go out again (DUP) on the next
        // connection; statuses do not (each connection signs its own).
        let again: Vec<(Msg, u64)> = in_flight
            .into_iter()
            .filter(|f| f.msg.t != Topic::Status)
            .map(|f| (Msg { dup: true, ..f.msg }, f.generation))
            .collect();
        outbox.requeue(again);
        let error = match end {
            End::Closed => return,
            End::Changed => {
                host.event(LinkEvent::Down { epoch, error: None, retry_in_ms: None });
                backoff.reset();
                continue;
            }
            End::Error(e) => e,
        };
        let step = backoff.next(subscribed_at.is_some_and(|at: Instant| at.elapsed() >= timing.healthy_after));
        let delay = step + jitter(step);
        host.event(LinkEvent::Down { epoch, error: Some(error), retry_in_ms: Some(delay.as_millis() as u64) });
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            changed = cfg.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff.reset();
                continue;
            }
        }
    }
}

/// The reconnect steps (I.2): 1, 2, 4 … up to the maximum; back to the
/// minimum after a healthy connection or a new configuration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Backoff {
    step: Duration,
    min: Duration,
    max: Duration,
}

impl Backoff {
    pub(crate) fn new(t: &Timing) -> Self {
        Backoff { step: t.backoff_min, min: t.backoff_min, max: t.backoff_max }
    }

    pub(crate) fn reset(&mut self) {
        self.step = self.min;
    }

    /// The wait (before jitter) after a failed connection; `healthy`: it
    /// stayed subscribed long enough to start again from the minimum.
    pub(crate) fn next(&mut self, healthy: bool) -> Duration {
        if healthy {
            self.reset();
        }
        let now = self.step;
        self.step = (self.step * 2).min(self.max);
        now
    }
}

/// 0–20 % of the step, at least 0–250 ms.
pub(crate) fn jitter(step: Duration) -> Duration {
    let span = (step.as_millis() as u64 / 5).max(250);
    Duration::from_millis(rand::random::<u64>() % (span + 1))
}

fn next_id(last: &mut u16, in_flight: &VecDeque<InFlight>) -> u16 {
    loop {
        *last = last.wrapping_add(1);
        if *last > SUBSCRIBE_ID && !in_flight.iter().any(|f| f.id == *last) {
            return *last;
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|_| "the car-control service stopped".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn session(
    cfg: &LinkConfig,
    cfg_rx: &mut watch::Receiver<Option<LinkConfig>>,
    host: &Arc<dyn Host>,
    outbox: &Outbox,
    timing: &Timing,
    subscribed_at: &mut Option<Instant>,
    epoch_out: &mut Option<u64>,
    in_flight: &mut VecDeque<InFlight>,
) -> End {
    // The connect phase: a configuration change abandons it at once.
    let start = tokio::select! {
        r = connect(cfg, host, timing) => r,
        changed = cfg_rx.changed() => return if changed.is_ok() { End::Changed } else { End::Closed },
    };
    let (mut stream, mut buf, epoch) = match start {
        Ok(x) => x,
        Err(e) => return End::Error(e),
    };
    *epoch_out = Some(epoch);
    let r = connected(cfg, cfg_rx, host, outbox, timing, &mut stream, &mut buf, epoch, subscribed_at, in_flight).await;
    match r {
        Ok(end) => end,
        Err(e) => End::Error(e),
    }
}

/// TCP + TLS, CONNECT with the will, CONNACK, SUBSCRIBE.
async fn connect(cfg: &LinkConfig, host: &Arc<dyn Host>, timing: &Timing) -> Result<(Box<dyn Stream>, Vec<u8>, u64), String> {
    if !cfg.broker.tls && !cfg!(test) {
        return Err("The broker address must use mqtts://".into());
    }
    let h = host.clone();
    let plan = blocking(move || h.begin_connection()).await??;
    let verify = match cfg.pin {
        Some(p) => Verify::SpkiSha256(p),
        // SPEC-Q45: without a pin, public CA roots and the host name.
        None => Verify::WebPki,
    };
    let mut stream = wire::open(&cfg.broker, verify, timing.connect).await?;
    let will_topic = cfg.topic(Topic::Will);
    let will = Will { topic: &will_topic, payload: &plan.will, qos: 0, retain: false };
    let client_id = format!("smpi-{}", cfg.car);
    send_within(&mut stream, &wire::connect_packet(&client_id, &cfg.user, &cfg.pass, KEEPALIVE_SECS, Some(&will)), timing.connect).await?;
    let mut buf = Vec::new();
    match tokio::time::timeout(timing.connect, wire::next_packet(&mut stream, &mut buf, MAX_PACKET)).await {
        Err(_) => return Err("The broker did not answer the MQTT connect".into()),
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Packet::ConnAck { code: 0 })) => {}
        Ok(Ok(Packet::ConnAck { code })) => return Err(wire::connack_error(code)),
        Ok(Ok(_)) => return Err("The broker sent something else before accepting the connection".into()),
    }
    send_within(&mut stream, &wire::subscribe_packet(SUBSCRIBE_ID, &[cfg.topic(Topic::Req)], 1), timing.connect).await?;
    Ok((stream, buf, plan.epoch))
}

#[allow(clippy::too_many_arguments)]
async fn connected(
    cfg: &LinkConfig,
    cfg_rx: &mut watch::Receiver<Option<LinkConfig>>,
    host: &Arc<dyn Host>,
    outbox: &Outbox,
    timing: &Timing,
    stream: &mut Box<dyn Stream>,
    buf: &mut Vec<u8>,
    epoch: u64,
    subscribed_at: &mut Option<Instant>,
    in_flight: &mut VecDeque<InFlight>,
) -> Result<End, String> {
    let req_topic = cfg.topic(Topic::Req);
    // Every write may take at most the PUBACK limit (a stalled socket).
    let w = timing.puback;
    let mut last_id: u16 = SUBSCRIBE_ID;
    let mut subscribed = false;
    let mut last_heard = Instant::now();
    let mut last_ping = Instant::now();
    let suback_by = Instant::now() + timing.connect;
    let mut tick = tokio::time::interval(timing.tick);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            packet = wire::next_packet(stream, buf, MAX_PACKET) => {
                last_heard = Instant::now();
                match packet? {
                    Packet::SubAck { id: SUBSCRIBE_ID, codes } if !subscribed => {
                        if codes != [0x01] {
                            return Err("The broker did not allow the command topic".into());
                        }
                        subscribed = true;
                        *subscribed_at = Some(Instant::now());
                        let h = host.clone();
                        let first = blocking(move || h.subscribed(epoch)).await??;
                        if let Some(bytes) = first {
                            let msg = Msg { epoch: Some(epoch), ..Msg::new(Topic::Status, bytes) };
                            send_msg(cfg, stream, in_flight, &mut last_id, msg, u64::MAX, true, w).await?;
                        }
                        host.event(LinkEvent::Up { epoch, broker: cfg.broker.display() });
                        drain(cfg, host, stream, outbox, in_flight, &mut last_id, epoch, w).await?;
                    }
                    Packet::Publish { topic, payload, qos, id, .. } => {
                        if qos == 2 {
                            return Err("The broker sent a QoS 2 message".into());
                        }
                        if !subscribed || topic != req_topic {
                            if let (1, Some(id)) = (qos, id) {
                                send_within(stream, &wire::puback_packet(id), w).await?;
                            }
                            continue;
                        }
                        // One at a time, in arrival order; PUBACK only after the
                        // receipt is saved (SPEC-Q47).
                        let h = host.clone();
                        let handled = tokio::time::timeout(timing.handle, blocking(move || h.handle_req(payload))).await;
                        match handled {
                            Ok(Ok(Ok(()))) => {}
                            Ok(Ok(Err(e))) | Ok(Err(e)) => return Err(format!("Could not save the command record: {e}")),
                            Err(_) => return Err("Could not save the command record in time".into()),
                        }
                        if let (1, Some(id)) = (qos, id) {
                            send_within(stream, &wire::puback_packet(id), w).await?;
                        }
                        drain(cfg, host, stream, outbox, in_flight, &mut last_id, epoch, w).await?;
                    }
                    Packet::PubAck { id } => {
                        if let Some(f) = in_flight.iter().position(|f| f.id == id).and_then(|i| in_flight.remove(i)) {
                            if f.first_status {
                                let h = host.clone();
                                blocking(move || h.first_status_acked(epoch)).await?;
                            }
                            if let Some(ack) = f.msg.ack.clone() {
                                let h = host.clone();
                                blocking(move || h.res_acked(ack)).await?;
                            }
                        }
                        if subscribed {
                            drain(cfg, host, stream, outbox, in_flight, &mut last_id, epoch, w).await?;
                        }
                    }
                    _ => {}
                }
            }
            _ = outbox.notify.notified(), if subscribed => {
                drain(cfg, host, stream, outbox, in_flight, &mut last_id, epoch, w).await?;
            }
            _ = tick.tick() => {
                let now = Instant::now();
                if !subscribed && now >= suback_by {
                    return Err("The broker did not answer the subscription".into());
                }
                if now.duration_since(last_heard) > timing.silent {
                    return Err("The broker stopped answering".into());
                }
                if in_flight.front().is_some_and(|f| now.duration_since(f.sent_at) > timing.puback) {
                    return Err("The broker did not acknowledge a message in time".into());
                }
                if now.duration_since(last_ping) >= timing.ping_every {
                    last_ping = now;
                    send_within(stream, &wire::pingreq_packet(), w).await?;
                }
            }
            changed = cfg_rx.changed() => {
                // An owner's change: DISCONNECT first, so SM gets no will.
                let _ = send_within(stream, &wire::disconnect_packet(), w).await;
                return Ok(if changed.is_ok() { End::Changed } else { End::Closed });
            }
        }
    }
}

/// One write that must finish within `limit`; otherwise the connection is
/// treated as dead (a half-open uplink would block it for many minutes).
async fn send_within(stream: &mut Box<dyn Stream>, bytes: &[u8], limit: Duration) -> Result<(), String> {
    match tokio::time::timeout(limit, wire::send(stream, bytes)).await {
        Ok(r) => r,
        Err(_) => Err("The connection to the broker stalled".into()),
    }
}

#[cfg(test)]
pub(crate) async fn send_within_for_tests(stream: &mut Box<dyn Stream>, bytes: &[u8], limit: Duration) -> Result<(), String> {
    send_within(stream, bytes, limit).await
}

/// Publish one message at QoS 1, retain 0, except `sched`: retain 1, the only
/// retained topic (C.1, S.2). It is tracked before the write, so a failed
/// write still counts as unacknowledged.
#[allow(clippy::too_many_arguments)]
async fn send_msg(
    cfg: &LinkConfig,
    stream: &mut Box<dyn Stream>,
    in_flight: &mut VecDeque<InFlight>,
    last_id: &mut u16,
    msg: Msg,
    generation: u64,
    first_status: bool,
    limit: Duration,
) -> Result<(), String> {
    let id = next_id(last_id, in_flight);
    let retain = msg.t == Topic::Sched;
    let packet = wire::publish_packet(&cfg.topic(msg.t), &msg.bytes, 1, retain, msg.dup, id);
    in_flight.push_back(InFlight { id, msg, generation, sent_at: Instant::now(), first_status });
    send_within(stream, &packet, limit).await
}

/// Send what waits, up to the in-flight limits (`res` first, then statuses,
/// then `log`). A status signed for another connection is discarded; one that
/// waited too long is discarded and the host asked for a fresh one.
#[allow(clippy::too_many_arguments)]
async fn drain(
    cfg: &LinkConfig,
    host: &Arc<dyn Host>,
    stream: &mut Box<dyn Stream>,
    outbox: &Outbox,
    in_flight: &mut VecDeque<InFlight>,
    last_id: &mut u16,
    epoch: u64,
    limit: Duration,
) -> Result<(), String> {
    while in_flight.len() < MAX_IN_FLIGHT {
        let log_ok = in_flight.iter().filter(|f| f.msg.t == Topic::Log).count() < MAX_LOG_IN_FLIGHT;
        let Some((msg, generation, queued)) = outbox.pop(log_ok) else { break };
        if msg.t == Topic::Status {
            if msg.epoch != Some(epoch) {
                continue;
            }
            if queued.elapsed() > STATUS_STALE {
                host.event(LinkEvent::StatusStale { epoch });
                continue;
            }
        }
        let mark = msg.sent.clone();
        send_msg(cfg, stream, in_flight, last_id, msg, generation, false, limit).await?;
        if let (Some(m), Some(now)) = (mark, host.mono_ms()) {
            m.mark(now);
        }
    }
    Ok(())
}
