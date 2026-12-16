//! The carlink lease: one JSON-lines conversation during which the BLE owner
//! (the telemetry daemon, or `sentryusb-ble-action carlink-lease` on its own)
//! serves only this caller's reads and sends, one after another
//! (docs/car-control-pi-design.md, P3.1 and P3.3).
//!
//! ```text
//! → {"n":1,"op":"hello"}                    ← {"n":1,"t0":..,"t1":..,"r":{"hello":{"via":"daemon","vcsec":true,"infotainment":false}}}
//! → {"n":2,"op":"bcs"}                      ← {"n":2,..,"r":{"bcs":{…}}}
//! → {"n":3,"op":"read","what":"drive"}      ← {"n":3,..,"r":{"drive":{…}}}
//! → {"n":4,"op":"whitelist"}                ← {"n":4,..,"r":{"whitelist":[…]}}
//! → {"n":5,"op":"wake","not_after":123456}  ← {"n":5,..,"r":{"send":{…SendOutcome}}}
//! → {"n":6,"op":"send","cmd":{"c":"lock"},"not_after":123460}  ← {"n":6,..,"r":{"send":{…}}}
//! → {"op":"cancel"}                         (no reply; sets the lease's cancel flag at once)
//! → {"n":7,"op":"bye"}                      ← {"n":7,..,"r":"bye"} and the lease ends
//!    any op                                 ← {"n":k,..,"r":{"err":{"kind":"…","msg":"…"}}}
//! ```
//!
//! Times (`t0`, `t1`, `not_after`) are absolute `CLOCK_MONOTONIC` milliseconds
//! ([`mono_ms`]), the same clock in the API, the helper and the daemon. The lease
//! never decides whether a command may run (the Park gate is the API's); it only
//! reads and sends, and refuses to write a frame after `not_after` or once the
//! lease is cancelled. A caller that is gone (end of input with no `bye`)
//! cancels its lease, but for a heating stop (see [`serve_lines`]).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::actions::{self, ActionPayload};
use crate::carlink::cmd::CarCmd;
use crate::carlink::read::{Bcs, ReadWhat, Snap, WhitelistEntry};
use crate::manager::{PersistentSession, SendGuard};

/// Longest line either side may send, newline excluded.
pub const LINE_MAX: usize = 16 * 1024;

/// The first line a lease client sends on the daemon's socket.
pub const LEASE_VERB: &str = "carlink-lease";

/// `CLOCK_MONOTONIC` in milliseconds: one clock for every process on the Pi.
#[cfg(unix)]
pub fn mono_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec; CLOCK_MONOTONIC always exists on Linux.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1000) + (ts.tv_nsec as u64) / 1_000_000
}

/// Off Unix there is no shared clock; a process-local one keeps the code
/// building (the Pi is Linux).
#[cfg(not(unix))]
pub fn mono_ms() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// One operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Hello,
    Bcs,
    Read { what: ReadWhat },
    Whitelist,
    Wake { not_after: u64 },
    Send {
        #[serde(deserialize_with = "crate::carlink::cmd::deserialize_strict")]
        cmd: CarCmd,
        not_after: u64,
    },
    Cancel,
    Bye,
}

/// One request line: `n` (absent only on `cancel`) and the op.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    #[serde(flatten)]
    pub op: Op,
}

/// What the car answered to a send it received and decoded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarReply {
    Ok,
    /// OK, and the car said it already was in that state ("already_set", …).
    Already(String),
    /// The car said no, with its reason.
    Refused(String),
}

/// Nothing of the action was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotSent {
    /// `not_after` had passed (the gate read is too old or the deadline is near).
    Guard,
    Cancelled,
    Connect(String),
    Handshake(String),
}

/// Why a written send has no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownWhy {
    Timeout,
    Transport,
    Unreadable,
}

/// The outcome of one guarded send (`PersistentSession::send_once`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendOutcome {
    NotSent(NotSent),
    Replied(CarReply),
    /// The car answered that it did not run it (I.5 "not run"): a SessionInfo
    /// refresh, OPERATIONSTATUS_WAIT, or a MessageFault BUSY, INVALID_SIGNATURE,
    /// INVALID_TOKEN_OR_COUNTER, INCORRECT_EPOCH, TIME_EXPIRED, REPEATED_COUNTER.
    NotExecuted(String),
    /// Written, no usable answer: the car may have run it (no reply, an
    /// unreadable reply, a VCSEC WAIT, MessageFault TIMEOUT or INTERNAL).
    Unknown { why: UnknownWhy, msg: String },
    /// A key add's key-card request was written (E.3 `key-add`): the car shows
    /// it and applies it after a key-card tap. Not a final answer; the caller
    /// polls the whitelist.
    WaitingForTap,
}

/// The class of an op that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrKind {
    Connect,
    Handshake,
    Timeout,
    /// The car answered with a refusal (a MessageFault on a read).
    Refused,
    Unreadable,
    /// The command failed `CarCmd::build` or names the Pi's own key: nothing sent.
    Invalid,
    /// A line that is not a valid op (the lease ends).
    Protocol,
    Other,
}

/// A failed op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpErr {
    pub kind: ErrKind,
    pub msg: String,
}

/// The answer to one op (`r`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Hello { via: String, vcsec: bool, infotainment: bool },
    Bcs(Bcs),
    Whitelist(Vec<WhitelistEntry>),
    Send(SendOutcome),
    Err { kind: ErrKind, msg: String },
    Bye,
    /// A GVD reading, tagged by its sub-state: `{"drive":{…}}`.
    #[serde(untagged)]
    Read(Snap),
}

impl From<OpErr> for Reply {
    fn from(e: OpErr) -> Reply {
        Reply::Err { kind: e.kind, msg: e.msg }
    }
}

/// One reply line. `t0`/`t1` are taken around the op in the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpReply {
    pub n: u64,
    pub t0: u64,
    pub t1: u64,
    pub r: Reply,
}

/// The first line the server writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "lease", rename_all = "snake_case")]
pub enum LeaseStart {
    Ok { via: String },
    /// `kind`: `ble_off`, `no_vin`, `no_key`, `radio_busy`, `busy`, `other`.
    Err { kind: String, msg: String },
}

/// What a lease server needs from the BLE session. `PersistentSession`
/// implements it; tests fake it.
pub trait LeaseCar: Sync {
    fn bcs(&self) -> impl Future<Output = Result<Bcs, OpErr>> + Send;
    fn read(&self, what: ReadWhat) -> impl Future<Output = Result<Snap, OpErr>> + Send;
    fn whitelist(&self) -> impl Future<Output = Result<Vec<WhitelistEntry>, OpErr>> + Send;
    fn send_once(&self, action: ActionPayload, guard: SendGuard) -> impl Future<Output = SendOutcome> + Send;
    /// Write a key add's unsigned key-card request (`CarCmd::tap_request`) as
    /// one frame, `guard` checked right before the write, no session and no
    /// signature. `WaitingForTap` once written.
    fn send_tap(&self, frame: Vec<u8>, guard: SendGuard) -> impl Future<Output = SendOutcome> + Send {
        let _ = (frame, guard);
        async { SendOutcome::NotSent(NotSent::Connect("key-card requests are not supported here".into())) }
    }
    /// Which domain sessions are established, without BLE traffic.
    fn domain_sessions(&self) -> impl Future<Output = (bool, bool)> + Send;
    /// The Pi's own BLE public key (never removable through a lease).
    fn own_public_key(&self) -> Vec<u8>;
}

/// Serve one op. `cancel` is the lease's flag: once set, no frame is written.
pub async fn serve_op<C: LeaseCar>(car: &C, op: Op, cancel: &Arc<AtomicBool>, via: &str) -> Reply {
    let guard = |not_after: u64| SendGuard { not_after_mono_ms: not_after, cancel: Arc::clone(cancel) };
    match op {
        Op::Hello => {
            let (vcsec, infotainment) = car.domain_sessions().await;
            Reply::Hello { via: via.to_string(), vcsec, infotainment }
        }
        Op::Bcs => car.bcs().await.map_or_else(Reply::from, Reply::Bcs),
        Op::Read { what } => match car.read(what).await {
            Ok(snap) if snap.what() == what => Reply::Read(snap),
            Ok(other) => Reply::Err {
                kind: ErrKind::Other,
                msg: format!("asked for {what:?}, got {:?}", other.what()),
            },
            Err(e) => e.into(),
        },
        Op::Whitelist => car.whitelist().await.map_or_else(Reply::from, Reply::Whitelist),
        Op::Wake { not_after } => Reply::Send(car.send_once(actions::wake_vehicle(), guard(not_after)).await),
        Op::Send { cmd, not_after } => {
            // E.3: a key add is only ever the unsigned key-card request.
            if let Some(frame) = cmd.tap_request() {
                return match frame {
                    Ok(f) => Reply::Send(car.send_tap(f, guard(not_after)).await),
                    Err(e) => Reply::Err { kind: ErrKind::Invalid, msg: e.to_string() },
                };
            }
            let action = match cmd.check_not_own_key(&car.own_public_key()).and_then(|()| cmd.build()) {
                Ok(a) => a,
                Err(e) => return Reply::Err { kind: ErrKind::Invalid, msg: e.to_string() },
            };
            Reply::Send(car.send_once(action, guard(not_after)).await)
        }
        Op::Cancel => {
            cancel.store(true, Ordering::SeqCst);
            Reply::Err { kind: ErrKind::Protocol, msg: "cancel has no reply".into() }
        }
        Op::Bye => Reply::Bye,
    }
}

/// How long a lease may sit idle, and last in all.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub idle: Duration,
    pub total: Duration,
}

/// P3.1: 10 s without an op, 150 s in all.
pub const LIMITS: Limits = Limits { idle: Duration::from_secs(10), total: Duration::from_secs(150) };

/// Why a lease ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseEnd {
    Bye,
    Eof,
    Idle,
    Total,
    Protocol(String),
    Write(String),
}

enum Item {
    Line(OpLine),
    Bad(String),
}

/// Read one line of at most `max` bytes (newline excluded). `Ok(None)` at EOF;
/// `Err(msg)` for an oversize or non-UTF-8 line or an I/O error.
async fn read_line_limited<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> Result<Option<String>, String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = r.fill_buf().await.map_err(|e| format!("read: {e}"))?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err("line without a newline at end of input".into());
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        buf.extend_from_slice(&chunk[..take]);
        r.consume(take);
        if buf.len() > max + 1 || (!done && buf.len() > max) {
            return Err(format!("line longer than {max} bytes"));
        }
        if done {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return String::from_utf8(buf).map(Some).map_err(|_| "line is not UTF-8".into());
        }
    }
}

async fn write_line<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, v: &T) -> Result<(), String> {
    let mut s = serde_json::to_string(v).map_err(|e| format!("encode: {e}"))?;
    s.push('\n');
    w.write_all(s.as_bytes()).await.map_err(|e| format!("write: {e}"))?;
    w.flush().await.map_err(|e| format!("flush: {e}"))
}

/// Drive a whole lease: read op lines from `reader`, answer each on `writer` in
/// order, honour `{"op":"cancel"}` at any time (it sets `cancel` from the reading
/// task, so it takes effect while an op waits on the car), and end on `bye`, end
/// of input, `limits.idle` without an op or `limits.total` in all. The caller has
/// already written the [`LeaseStart`] line.
///
/// End of input with no `bye` before it: the caller is gone, so `cancel` is set
/// and nothing more is written for it. One exception: a heating stop it already
/// asked for still goes out within its own `not_after` (about 2 s), or a Stop
/// pressed right before the API restarts would be lost and the car heat on.
/// `{"op":"cancel"}` stops that one too. A frame already written keeps its
/// answer: the flag is only looked at before a write.
pub async fn serve_lines<R, W, C>(
    reader: R,
    writer: &mut W,
    car: &C,
    via: &str,
    limits: Limits,
    cancel: Arc<AtomicBool>,
) -> LeaseEnd
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    C: LeaseCar,
{
    serve_lines_with(reader, writer, car, via, limits, cancel, |_, _| {}).await
}

/// [`serve_lines`], telling `on_sent` every `send` and how it ended, before its
/// reply goes out.
pub async fn serve_lines_with<R, W, C>(
    reader: R,
    writer: &mut W,
    car: &C,
    via: &str,
    limits: Limits,
    cancel: Arc<AtomicBool>,
    mut on_sent: impl FnMut(&CarCmd, &SendOutcome),
) -> LeaseEnd
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    C: LeaseCar,
{
    let (tx, mut rx) = mpsc::channel::<Item>(64);
    let reader_cancel = Arc::clone(&cancel);
    // Set by `{"op":"cancel"}` alone: what a heating stop looks at.
    let asked = Arc::new(AtomicBool::new(cancel.load(Ordering::SeqCst)));
    let reader_asked = Arc::clone(&asked);
    let reading = tokio::spawn(async move {
        let mut reader = reader;
        let mut bye = false;
        loop {
            let item = match read_line_limited(&mut reader, LINE_MAX).await {
                Ok(None) => {
                    if !bye {
                        reader_cancel.store(true, Ordering::SeqCst);
                    }
                    return;
                }
                Ok(Some(line)) if line.trim().is_empty() => continue,
                Ok(Some(line)) => match serde_json::from_str::<OpLine>(&line) {
                    Ok(OpLine { op: Op::Cancel, .. }) => {
                        reader_asked.store(true, Ordering::SeqCst);
                        reader_cancel.store(true, Ordering::SeqCst);
                        continue;
                    }
                    Ok(l) if l.n.is_none() => Item::Bad("op without n".into()),
                    Ok(l) => {
                        bye |= l.op == Op::Bye;
                        Item::Line(l)
                    }
                    Err(e) => Item::Bad(format!("not an op: {e}")),
                },
                // The connection broke, or the input ended inside a line.
                Err(msg) => {
                    reader_cancel.store(true, Ordering::SeqCst);
                    Item::Bad(msg)
                }
            };
            let bad = matches!(item, Item::Bad(_));
            if tx.send(item).await.is_err() || bad {
                return;
            }
        }
    });

    let started = Instant::now();
    let end = loop {
        let left = limits.total.saturating_sub(started.elapsed());
        if left.is_zero() {
            break LeaseEnd::Total;
        }
        let item = match tokio::time::timeout(limits.idle.min(left), rx.recv()).await {
            Err(_) => {
                break if started.elapsed() >= limits.total { LeaseEnd::Total } else { LeaseEnd::Idle };
            }
            Ok(None) => break LeaseEnd::Eof,
            Ok(Some(item)) => item,
        };
        let line = match item {
            Item::Bad(msg) => {
                let t = mono_ms();
                let r = OpReply { n: 0, t0: t, t1: t, r: Reply::Err { kind: ErrKind::Protocol, msg: msg.clone() } };
                let _ = write_line(writer, &r).await;
                break LeaseEnd::Protocol(msg);
            }
            Item::Line(l) => l,
        };
        let n = line.n.unwrap_or(0);
        let bye = line.op == Op::Bye;
        let sending = match &line.op {
            Op::Send { cmd, .. } => Some(cmd.clone()),
            _ => None,
        };
        let flag = if sending.as_ref().is_some_and(CarCmd::is_heat_stop) { &asked } else { &cancel };
        let t0 = mono_ms();
        let r = serve_op(car, line.op, flag, via).await;
        let t1 = mono_ms();
        if let (Some(cmd), Reply::Send(o)) = (&sending, &r) {
            on_sent(cmd, o);
        }
        if let Err(e) = write_line(writer, &OpReply { n, t0, t1, r }).await {
            break LeaseEnd::Write(e);
        }
        if bye {
            break LeaseEnd::Bye;
        }
    };
    reading.abort();
    end
}

fn op_err(e: &anyhow::Error) -> OpErr {
    OpErr { kind: crate::manager::op_error_kind(e), msg: one_line(&format!("{e:#}")) }
}

/// A message on one line, at most 300 chars.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect()
}

impl LeaseCar for PersistentSession {
    async fn bcs(&self) -> Result<Bcs, OpErr> {
        self.body_controller_state().await.map(|s| Bcs::from_proto(&s)).map_err(|e| op_err(&e))
    }

    async fn read(&self, what: ReadWhat) -> Result<Snap, OpErr> {
        use crate::carlink::read::{
            ChargeSnap, ClimateSnap, ClosuresSnap, DriveSnap, LocationSnap, MediaSnap, SwUpdateSnap,
        };
        let r: anyhow::Result<Snap> = async {
            Ok(match what {
                ReadWhat::Drive => Snap::Drive(DriveSnap::from_proto(&self.get_drive().await?)),
                ReadWhat::Charge => Snap::Charge(ChargeSnap::from_proto(&self.get_charge().await?)),
                ReadWhat::Climate => Snap::Climate(ClimateSnap::from_proto(&self.get_climate().await?)),
                ReadWhat::Closures => Snap::Closures(ClosuresSnap::from_proto(&self.get_closures().await?)),
                ReadWhat::Location => Snap::Location(LocationSnap::from_proto(&self.get_location().await?)),
                ReadWhat::Media => Snap::Media(MediaSnap::from_proto(&self.get_media().await?)),
                ReadWhat::SwUpdate => Snap::SwUpdate(SwUpdateSnap::from_proto(&self.get_software_update().await?)),
                ReadWhat::ChargeSched => Snap::ChargeSched(self.get_charge_schedules().await?),
                ReadWhat::PrecondSched => Snap::PrecondSched(self.get_precondition_schedules().await?),
            })
        }
        .await;
        r.map_err(|e| op_err(&e))
    }

    async fn whitelist(&self) -> Result<Vec<WhitelistEntry>, OpErr> {
        PersistentSession::whitelist(self).await.map_err(|e| op_err(&e))
    }

    async fn send_once(&self, action: ActionPayload, guard: SendGuard) -> SendOutcome {
        PersistentSession::send_once(self, action, guard).await
    }

    async fn send_tap(&self, frame: Vec<u8>, guard: SendGuard) -> SendOutcome {
        PersistentSession::send_tap_once(self, frame, guard).await
    }

    async fn domain_sessions(&self) -> (bool, bool) {
        PersistentSession::domain_sessions(self).await
    }

    fn own_public_key(&self) -> Vec<u8> {
        self.public_key().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::carlink::read::{DriveSnap, ShiftFull};
    use crate::proto::universal_message::Domain;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, BufReader};

    #[derive(Default)]
    struct FakeCar {
        log: Mutex<Vec<String>>,
        /// How long a send waits on "the car" before checking the guard.
        send_delay_ms: u64,
        /// How long "the car" takes to answer a written frame.
        reply_delay_ms: u64,
    }

    fn bcs() -> Bcs {
        Bcs::from_proto(&crate::proto::vcsec::VehicleStatus { vehicle_sleep_status: 1, ..Default::default() })
    }

    impl LeaseCar for FakeCar {
        async fn bcs(&self) -> Result<Bcs, OpErr> {
            self.log.lock().unwrap().push("bcs".into());
            Ok(bcs())
        }
        async fn read(&self, what: ReadWhat) -> Result<Snap, OpErr> {
            self.log.lock().unwrap().push(format!("read {what:?}"));
            match what {
                ReadWhat::Drive => Ok(Snap::Drive(DriveSnap { shift: Some(ShiftFull::P), speed: Some(0.0) })),
                _ => Err(OpErr { kind: ErrKind::Timeout, msg: "no answer".into() }),
            }
        }
        async fn whitelist(&self) -> Result<Vec<WhitelistEntry>, OpErr> {
            Ok(vec![WhitelistEntry { pub65: vec![4; 65], role: 2, slot: 0 }])
        }
        async fn send_once(&self, action: ActionPayload, guard: SendGuard) -> SendOutcome {
            tokio::time::sleep(Duration::from_millis(self.send_delay_ms)).await;
            if let Err(ns) = crate::manager::guard_check(mono_ms(), &guard) {
                self.log.lock().unwrap().push(format!("not sent {ns:?}"));
                return SendOutcome::NotSent(ns);
            }
            self.log.lock().unwrap().push(format!("send {:?} {}", action.domain, hex::encode(&action.inner)));
            tokio::time::sleep(Duration::from_millis(self.reply_delay_ms)).await;
            SendOutcome::Replied(CarReply::Ok)
        }
        async fn domain_sessions(&self) -> (bool, bool) {
            (true, false)
        }
        fn own_public_key(&self) -> Vec<u8> {
            vec![4; 65]
        }
    }

    #[test]
    fn op_and_reply_lines_round_trip() {
        let far = 1u64 << 50;
        let ops = [
            (r#"{"n":1,"op":"hello"}"#, Op::Hello),
            (r#"{"n":2,"op":"bcs"}"#, Op::Bcs),
            (r#"{"n":3,"op":"read","what":"sw_update"}"#, Op::Read { what: ReadWhat::SwUpdate }),
            (r#"{"n":4,"op":"whitelist"}"#, Op::Whitelist),
            (r#"{"n":5,"op":"wake","not_after":123456}"#, Op::Wake { not_after: 123_456 }),
            (r#"{"n":6,"op":"send","cmd":{"c":"lock"},"not_after":123460}"#, Op::Send { cmd: CarCmd::Lock, not_after: 123_460 }),
            (r#"{"n":7,"op":"bye"}"#, Op::Bye),
        ];
        for (j, op) in ops {
            let l: OpLine = serde_json::from_str(j).unwrap();
            assert_eq!(l.op, op, "{j}");
            assert_eq!(serde_json::to_string(&l).unwrap(), j);
        }
        let c: OpLine = serde_json::from_str(r#"{"op":"cancel"}"#).unwrap();
        assert_eq!((c.n, c.op), (None, Op::Cancel));
        for bad in [
            r#"{"n":1,"op":"send","cmd":{"c":"closure","part":"trunk","mv":"move"},"not_after":1}"#,
            r#"{"n":1,"op":"raw","bytes":"1001"}"#,
            r#"{"n":1,"op":"send","cmd":{"c":"lock"}}"#,
            r#"{"n":1,"op":"send","cmd":{"c":"lock","x":1},"not_after":1}"#,
        ] {
            assert!(serde_json::from_str::<OpLine>(bad).is_err(), "{bad}");
        }
        let replies = [
            Reply::Hello { via: "daemon".into(), vcsec: true, infotainment: false },
            Reply::Bcs(bcs()),
            Reply::Read(Snap::Drive(DriveSnap { shift: Some(ShiftFull::D), speed: Some(far as f64) })),
            Reply::Whitelist(vec![]),
            Reply::Send(SendOutcome::NotSent(NotSent::Guard)),
            Reply::Send(SendOutcome::NotSent(NotSent::Connect("x".into()))),
            Reply::Send(SendOutcome::Replied(CarReply::Ok)),
            Reply::Send(SendOutcome::Replied(CarReply::Refused("low battery".into()))),
            Reply::Send(SendOutcome::NotExecuted("fault 1".into())),
            Reply::Send(SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: "m".into() }),
            Reply::Err { kind: ErrKind::Timeout, msg: "m".into() },
            Reply::Bye,
        ];
        for r in replies {
            let line = OpReply { n: 9, t0: 1, t1: 2, r };
            let j = serde_json::to_string(&line).unwrap();
            assert_eq!(serde_json::from_str::<OpReply>(&j).unwrap(), line, "{j}");
        }
        assert_eq!(
            serde_json::to_string(&OpReply { n: 7, t0: 1, t1: 2, r: Reply::Bye }).unwrap(),
            r#"{"n":7,"t0":1,"t1":2,"r":"bye"}"#
        );
        assert_eq!(
            serde_json::to_string(&Reply::Read(Snap::Drive(DriveSnap { shift: Some(ShiftFull::P), speed: None }))).unwrap(),
            r#"{"drive":{"shift":"P","speed":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Reply::Send(SendOutcome::NotSent(NotSent::Guard))).unwrap(),
            r#"{"send":{"not_sent":"guard"}}"#
        );
        for s in [LeaseStart::Ok { via: "direct".into() }, LeaseStart::Err { kind: "ble_off".into(), msg: "m".into() }] {
            let j = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<LeaseStart>(&j).unwrap(), s);
        }
        assert_eq!(serde_json::to_string(&LeaseStart::Ok { via: "daemon".into() }).unwrap(), r#"{"lease":"ok","via":"daemon"}"#);
    }

    async fn run_lease(input: String, car: &FakeCar, limits: Limits) -> (LeaseEnd, Vec<OpReply>) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (server_r, mut server_w) = tokio::io::split(server);
        let (mut client_r, mut client_w) = tokio::io::split(client);
        client_w.write_all(input.as_bytes()).await.unwrap();
        client_w.shutdown().await.unwrap();
        let end = serve_lines(BufReader::new(server_r), &mut server_w, car, "test", limits, Arc::new(AtomicBool::new(false))).await;
        drop(server_w);
        drop(client_w);
        let mut out = String::new();
        client_r.read_to_string(&mut out).await.unwrap();
        (end, out.lines().map(|l| serde_json::from_str(l).unwrap()).collect())
    }

    #[tokio::test]
    async fn a_lease_answers_in_order_and_ends_on_bye() {
        let car = FakeCar::default();
        let far = mono_ms() + 60_000;
        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            r#"{"n":1,"op":"hello"}"#,
            r#"{"n":2,"op":"bcs"}"#,
            r#"{"n":3,"op":"read","what":"drive"}"#,
            r#"{"n":4,"op":"read","what":"media"}"#,
            format_args!(r#"{{"n":5,"op":"send","cmd":{{"c":"closure","part":"trunk","mv":"open"}},"not_after":{far}}}"#),
            r#"{"n":6,"op":"bye"}"#,
            r#"{"n":7,"op":"bcs"}"#,
        );
        let (end, replies) = run_lease(input, &car, LIMITS).await;
        assert_eq!(end, LeaseEnd::Bye);
        assert_eq!(replies.iter().map(|r| r.n).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(replies[0].r, Reply::Hello { via: "test".into(), vcsec: true, infotainment: false });
        assert_eq!(replies[2].r, Reply::Read(Snap::Drive(DriveSnap { shift: Some(ShiftFull::P), speed: Some(0.0) })));
        assert_eq!(replies[3].r, Reply::Err { kind: ErrKind::Timeout, msg: "no answer".into() });
        assert_eq!(replies[4].r, Reply::Send(SendOutcome::Replied(CarReply::Ok)));
        assert!(replies.iter().all(|r| r.t0 <= r.t1));
        assert_eq!(
            car.log.lock().unwrap().clone(),
            vec!["bcs".to_string(), "read Drive".into(), "read Media".into(), format!("send {:?} 22022803", Domain::VehicleSecurity)]
        );
    }

    #[tokio::test]
    async fn guard_cancel_and_invalid_commands_send_nothing() {
        let car = FakeCar::default();
        // A not_after already in the past.
        let past = mono_ms().saturating_sub(1);
        let input = format!(
            "{}\n{}\n{}\n{{\"n\":4,\"op\":\"bye\"}}\n",
            format_args!(r#"{{"n":1,"op":"send","cmd":{{"c":"lock"}},"not_after":{past}}}"#),
            format_args!(r#"{{"n":2,"op":"wake","not_after":{past}}}"#),
            format_args!(r#"{{"n":3,"op":"send","cmd":{{"c":"set_charge_limit","pct":49}},"not_after":{}}}"#, mono_ms() + 60_000),
        );
        let (end, replies) = run_lease(input, &car, LIMITS).await;
        assert_eq!(end, LeaseEnd::Bye);
        assert_eq!(replies[0].r, Reply::Send(SendOutcome::NotSent(NotSent::Guard)));
        assert_eq!(replies[1].r, Reply::Send(SendOutcome::NotSent(NotSent::Guard)));
        assert!(matches!(&replies[2].r, Reply::Err { kind: ErrKind::Invalid, .. }));
        assert!(car.log.lock().unwrap().iter().all(|l| !l.starts_with("send")));
    }

    #[tokio::test]
    async fn cancel_takes_effect_while_a_send_waits() {
        let car = FakeCar { send_delay_ms: 300, ..Default::default() };
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_r, mut server_w) = tokio::io::split(server);
        let (client_r, mut client_w) = tokio::io::split(client);
        let far = mono_ms() + 60_000;
        let cancel = Arc::new(AtomicBool::new(false));
        let serve = serve_lines(BufReader::new(server_r), &mut server_w, &car, "test", LIMITS, Arc::clone(&cancel));
        let client = async {
            client_w
                .write_all(format!(r#"{{"n":1,"op":"send","cmd":{{"c":"honk"}},"not_after":{far}}}"#).as_bytes())
                .await
                .unwrap();
            client_w.write_all(b"\n").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            client_w.write_all(b"{\"op\":\"cancel\"}\n").await.unwrap();
            let mut lines = BufReader::new(client_r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            client_w.shutdown().await.unwrap();
            first
        };
        let (end, first) = tokio::join!(serve, client);
        assert_eq!(end, LeaseEnd::Eof);
        let r: OpReply = serde_json::from_str(&first).unwrap();
        assert_eq!(r.r, Reply::Send(SendOutcome::NotSent(NotSent::Cancelled)));
        assert!(cancel.load(Ordering::SeqCst));
    }

    /// One send whose caller writes `then` 50 ms later and goes away: how the
    /// lease ended, the sends `on_sent` was told, and the car's log.
    async fn a_caller_that_goes(car: &FakeCar, cmd: &str, then: &[u8]) -> (LeaseEnd, Vec<(CarCmd, SendOutcome)>, Vec<String>) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_r, mut server_w) = tokio::io::split(server);
        let (_client_r, mut client_w) = tokio::io::split(client);
        let far = mono_ms() + 60_000;
        let mut told = Vec::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let serve = serve_lines_with(BufReader::new(server_r), &mut server_w, car, "t", LIMITS, cancel, |c, o| {
            told.push((c.clone(), o.clone()));
        });
        let caller = async {
            client_w.write_all(format!("{{\"n\":1,\"op\":\"send\",\"cmd\":{cmd},\"not_after\":{far}}}\n").as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            client_w.write_all(then).await.unwrap();
            client_w.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(serve, caller);
        let log = car.log.lock().unwrap().clone();
        (end, told, log)
    }

    #[tokio::test]
    async fn nothing_is_written_for_a_caller_that_is_gone() {
        let trunk = CarCmd::Closure { part: crate::carlink::cmd::ClosurePart::Trunk, mv: crate::carlink::cmd::ClosureMove::Open };
        let json = serde_json::to_string(&trunk).unwrap();
        // Gone while the send waits for the link; also gone inside a line.
        for then in [&b""[..], &b"{\"n\":2"[..]] {
            let car = FakeCar { send_delay_ms: 300, ..Default::default() };
            let (_, told, log) = a_caller_that_goes(&car, &json, then).await;
            assert_eq!(told, [(trunk.clone(), SendOutcome::NotSent(NotSent::Cancelled))]);
            assert_eq!(log, ["not sent Cancelled"]);
        }
        // A `bye` is no caller that is gone, even with a send still waiting.
        let car = FakeCar { send_delay_ms: 300, ..Default::default() };
        let (end, told, _) = a_caller_that_goes(&car, &json, b"{\"n\":2,\"op\":\"bye\"}\n").await;
        assert_eq!((end, told), (LeaseEnd::Bye, vec![(trunk.clone(), SendOutcome::Replied(CarReply::Ok))]));
        // A frame already written keeps its answer.
        let car = FakeCar { reply_delay_ms: 300, ..Default::default() };
        let (end, told, log) = a_caller_that_goes(&car, &json, b"").await;
        assert_eq!((end, told), (LeaseEnd::Eof, vec![(trunk, SendOutcome::Replied(CarReply::Ok))]));
        assert_eq!(log.len(), 1);
    }

    #[tokio::test]
    async fn a_heating_stop_outlives_its_caller_but_not_a_cancel() {
        for stop in [CarCmd::BatteryPrecondition { on: false }, CarCmd::Climate { on: false }, CarCmd::DefrostMax { on: false }] {
            let json = serde_json::to_string(&stop).unwrap();
            let car = FakeCar { send_delay_ms: 300, ..Default::default() };
            let (_, told, _) = a_caller_that_goes(&car, &json, b"").await;
            assert_eq!(told, [(stop.clone(), SendOutcome::Replied(CarReply::Ok))]);
            let car = FakeCar { send_delay_ms: 300, ..Default::default() };
            let (_, told, _) = a_caller_that_goes(&car, &json, b"{\"op\":\"cancel\"}\n").await;
            assert_eq!(told, [(stop, SendOutcome::NotSent(NotSent::Cancelled))]);
        }
        // A heating start is like any other command.
        assert!(!CarCmd::Climate { on: true }.is_heat_stop());
    }

    #[tokio::test]
    async fn oversize_and_bad_lines_end_the_lease() {
        let car = FakeCar::default();
        let (end, replies) = run_lease(format!("{}\n", "x".repeat(LINE_MAX + 1)), &car, LIMITS).await;
        assert!(matches!(end, LeaseEnd::Protocol(_)), "{end:?}");
        assert!(matches!(replies[0].r, Reply::Err { kind: ErrKind::Protocol, .. }));
        let (end, _) = run_lease("{\"op\":\"bcs\"}\n".into(), &car, LIMITS).await;
        assert!(matches!(end, LeaseEnd::Protocol(_)), "op without n: {end:?}");
        let (end, _) = run_lease("{\"n\":1,\"op\":\"send\",\"cmd\":{\"c\":\"closure\",\"part\":\"frunk\",\"mv\":\"move\"},\"not_after\":1}\n".into(), &car, LIMITS).await;
        assert!(matches!(end, LeaseEnd::Protocol(_)), "MOVE cannot even be parsed: {end:?}");
        // A line of exactly LINE_MAX is read (and then refused as not an op).
        let (end, _) = run_lease(format!("{}\n", " ".repeat(LINE_MAX - 1) + "x"), &car, LIMITS).await;
        assert!(matches!(&end, LeaseEnd::Protocol(m) if m.starts_with("not an op")), "{end:?}");
        assert!(car.log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_idle_lease_ends() {
        let car = FakeCar::default();
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_r, mut server_w) = tokio::io::split(server);
        let limits = Limits { idle: Duration::from_millis(100), total: Duration::from_secs(5) };
        let end = serve_lines(BufReader::new(server_r), &mut server_w, &car, "t", limits, Arc::new(AtomicBool::new(false))).await;
        assert_eq!(end, LeaseEnd::Idle);
        drop(client);
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_r, mut server_w) = tokio::io::split(server);
        let limits = Limits { idle: Duration::from_secs(5), total: Duration::from_millis(100) };
        let end = serve_lines(BufReader::new(server_r), &mut server_w, &car, "t", limits, Arc::new(AtomicBool::new(false))).await;
        assert_eq!(end, LeaseEnd::Total);
        drop(client);
    }

    #[test]
    fn the_own_key_is_refused_before_build() {
        // serve_op checks the own key first: a valid key equal to the Pi's is
        // `invalid`, nothing sent.
        let gx = "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
        struct Own(Vec<u8>);
        impl LeaseCar for Own {
            async fn bcs(&self) -> Result<Bcs, OpErr> { unreachable!() }
            async fn read(&self, _: ReadWhat) -> Result<Snap, OpErr> { unreachable!() }
            async fn whitelist(&self) -> Result<Vec<WhitelistEntry>, OpErr> { unreachable!() }
            async fn send_once(&self, _: ActionPayload, _: SendGuard) -> SendOutcome { panic!("sent") }
            async fn domain_sessions(&self) -> (bool, bool) { (false, false) }
            fn own_public_key(&self) -> Vec<u8> { self.0.clone() }
        }
        let car = Own(hex::decode(gx).unwrap());
        let cmd: CarCmd = serde_json::from_str(&format!(r#"{{"c":"key_remove","pub65":"{gx}"}}"#)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let r = rt.block_on(serve_op(&car, Op::Send { cmd, not_after: u64::MAX }, &Arc::new(AtomicBool::new(false)), "t"));
        assert!(matches!(r, Reply::Err { kind: ErrKind::Invalid, ref msg } if msg.contains("own")), "{r:?}");
    }

    #[test]
    fn a_key_add_is_only_ever_the_key_card_request() {
        // E.3: never the signed send; the key-card request goes to `send_tap`.
        let gx = "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
        struct Tap(Mutex<Vec<Vec<u8>>>);
        impl LeaseCar for Tap {
            async fn bcs(&self) -> Result<Bcs, OpErr> { unreachable!() }
            async fn read(&self, _: ReadWhat) -> Result<Snap, OpErr> { unreachable!() }
            async fn whitelist(&self) -> Result<Vec<WhitelistEntry>, OpErr> { unreachable!() }
            async fn send_once(&self, _: ActionPayload, _: SendGuard) -> SendOutcome { panic!("signed send of a key add") }
            async fn send_tap(&self, frame: Vec<u8>, _: SendGuard) -> SendOutcome {
                self.0.lock().unwrap().push(frame);
                SendOutcome::WaitingForTap
            }
            async fn domain_sessions(&self) -> (bool, bool) { (false, false) }
            fn own_public_key(&self) -> Vec<u8> { vec![4; 65] }
        }
        let car = Tap(Mutex::new(Vec::new()));
        let cmd: CarCmd =
            serde_json::from_str(&format!(r#"{{"c":"key_add","pub65":"{gx}","role":"driver","form":"cloud_key"}}"#)).unwrap();
        let want = cmd.tap_request().unwrap().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let r = rt.block_on(serve_op(&car, Op::Send { cmd, not_after: u64::MAX }, &Arc::new(AtomicBool::new(false)), "t"));
        assert_eq!(r, Reply::Send(SendOutcome::WaitingForTap));
        assert_eq!(*car.0.lock().unwrap(), vec![want]);
        let bad: Result<CarCmd, _> =
            serde_json::from_str(&format!(r#"{{"c":"key_add","pub65":"{gx}","role":"owner","form":"cloud_key"}}"#));
        assert!(bad.is_err(), "an owner key can never be named");
    }
}
