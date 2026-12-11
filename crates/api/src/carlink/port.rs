//! The executor's way to the car (design P3.4 "Interfaces inside the API"):
//! a [`CarPort`] opens a [`Lease`], one JSON-lines conversation with the BLE
//! owner (`sentryusb-ble-action carlink-lease`, which talks to the telemetry
//! daemon or opens its own session). Tests use a simulated car instead.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sentryusb_tesla_ble::carlink::lease::{LEASE_VERB, LINE_MAX, LeaseStart, Op, OpLine, OpReply};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Notify;

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A cancel flag with a wake-up: set by `cancel`, the master switch going off
/// and unpair. The lease passes it on to the BLE side (`{"op":"cancel"}`), so a
/// send that has not been written yet is not written.
#[derive(Default, Debug)]
pub(crate) struct Cancel {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub(crate) fn new() -> Arc<Cancel> {
        Arc::new(Cancel::default())
    }
    pub(crate) fn set(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    pub(crate) fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    /// Returns once the flag is set.
    pub(crate) async fn wait(&self) {
        loop {
            let n = self.notify.notified();
            if self.is_set() {
                return;
            }
            n.await;
        }
    }
}

/// Why a lease or an op failed on the API side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PortError {
    /// The helper could not be started.
    Spawn(String),
    /// The helper's first line was `{"lease":"err",…}`.
    Lease { kind: String, msg: String },
    /// The helper's pipes failed or it ended.
    Io(String),
    /// No answer in time; the helper was stopped (the lease is over).
    OpTimeout,
    /// A line that is not what the protocol says.
    Protocol(String),
}

impl std::fmt::Display for PortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortError::Spawn(m) => write!(f, "could not start the BLE helper: {m}"),
            PortError::Lease { kind, msg } => write!(f, "Bluetooth is not available ({kind}): {msg}"),
            PortError::Io(m) => write!(f, "the BLE helper stopped: {m}"),
            PortError::OpTimeout => f.write_str("the BLE helper did not answer in time"),
            PortError::Protocol(m) => write!(f, "the BLE helper answered something unexpected: {m}"),
        }
    }
}

pub(crate) trait CarPort: Send + Sync {
    /// Open a lease. `cancel` is passed on to the BLE side while it lasts.
    fn lease(&self, cancel: Arc<Cancel>) -> BoxFut<'_, Result<Box<dyn Lease>, PortError>>;
    /// The Pi's own BLE public key (65 bytes), for the `key-remove`
    /// precondition (SPEC-Q75). None when it cannot be read.
    fn own_key(&self) -> Option<Vec<u8>>;
}

pub(crate) trait Lease: Send {
    /// One op, answered in order. `n` is filled in by the lease.
    fn op(&mut self, op: Op) -> BoxFut<'_, Result<OpReply, PortError>>;
    /// End the lease (`bye`); telemetry resumes.
    fn bye(self: Box<Self>) -> BoxFut<'static, ()>;
}

// ---------------------------------------------------------------- the helper

/// The production port: one `sentryusb-ble-action carlink-lease` child per
/// lease.
pub(crate) struct HelperPort {
    pub bin: PathBuf,
    pub key_path: PathBuf,
    /// Per op: the session's 15 s reply timeout plus a margin.
    pub op_timeout: Duration,
    /// The first line can take a connect and a handshake.
    pub start_timeout: Duration,
}

impl Default for HelperPort {
    fn default() -> Self {
        HelperPort {
            bin: PathBuf::from("/root/bin/sentryusb-ble-action"),
            key_path: PathBuf::from("/root/.ble/key_private.pem"),
            op_timeout: Duration::from_secs(25),
            start_timeout: Duration::from_secs(30),
        }
    }
}

struct HelperLease {
    child: Child,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    n: u64,
    op_timeout: Duration,
    watcher: tokio::task::JoinHandle<()>,
    dead: bool,
}

impl Drop for HelperLease {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// One line of at most [`LINE_MAX`] bytes; `None` at end of input.
async fn read_line(r: &mut BufReader<ChildStdout>) -> Result<Option<String>, PortError> {
    let mut buf = Vec::new();
    loop {
        let chunk = r.fill_buf().await.map_err(|e| PortError::Io(e.to_string()))?;
        if chunk.is_empty() {
            return if buf.is_empty() { Ok(None) } else { Err(PortError::Protocol("a line without a newline".into())) };
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        buf.extend_from_slice(&chunk[..take]);
        r.consume(take);
        if buf.len() > LINE_MAX + 1 {
            return Err(PortError::Protocol("a line too long".into()));
        }
        if done {
            buf.pop();
            return String::from_utf8(buf).map(Some).map_err(|_| PortError::Protocol("a line that is not UTF-8".into()));
        }
    }
}

async fn write_line(stdin: &tokio::sync::Mutex<ChildStdin>, line: &str) -> Result<(), PortError> {
    let mut w = stdin.lock().await;
    w.write_all(line.as_bytes()).await.map_err(|e| PortError::Io(e.to_string()))?;
    w.write_all(b"\n").await.map_err(|e| PortError::Io(e.to_string()))?;
    w.flush().await.map_err(|e| PortError::Io(e.to_string()))
}

impl HelperPort {
    async fn open(&self, cancel: Arc<Cancel>) -> Result<Box<dyn Lease>, PortError> {
        let mut child = tokio::process::Command::new(&self.bin)
            .arg(LEASE_VERB)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| PortError::Spawn(e.to_string()))?;
        let stdin = child.stdin.take().ok_or_else(|| PortError::Spawn("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| PortError::Spawn("no stdout".into()))?;
        let mut stdout = BufReader::new(stdout);
        let first = match tokio::time::timeout(self.start_timeout, read_line(&mut stdout)).await {
            Err(_) => return Err(PortError::OpTimeout),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(None)) => return Err(PortError::Io("the helper ended before the lease started".into())),
            Ok(Ok(Some(l))) => l,
        };
        match serde_json::from_str::<LeaseStart>(&first) {
            Ok(LeaseStart::Ok { .. }) => {}
            Ok(LeaseStart::Err { kind, msg }) => return Err(PortError::Lease { kind, msg }),
            Err(e) => return Err(PortError::Protocol(format!("first line: {e}"))),
        }
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let w = Arc::clone(&stdin);
        // `{"op":"cancel"}` goes out at once, also while an op waits on the car.
        let watcher = tokio::spawn(async move {
            cancel.wait().await;
            let _ = write_line(&w, r#"{"op":"cancel"}"#).await;
        });
        Ok(Box::new(HelperLease { child, stdin, stdout, n: 0, op_timeout: self.op_timeout, watcher, dead: false }))
    }
}

impl CarPort for HelperPort {
    fn lease(&self, cancel: Arc<Cancel>) -> BoxFut<'_, Result<Box<dyn Lease>, PortError>> {
        Box::pin(self.open(cancel))
    }

    fn own_key(&self) -> Option<Vec<u8>> {
        sentryusb_tesla_ble::keys::KeyPair::load(&self.key_path).ok().map(|k| k.pub_uncompressed)
    }
}

impl HelperLease {
    async fn op_inner(&mut self, op: Op) -> Result<OpReply, PortError> {
        if self.dead {
            return Err(PortError::Io("the lease has ended".into()));
        }
        self.n += 1;
        let n = self.n;
        let line = serde_json::to_string(&OpLine { n: Some(n), op }).map_err(|e| PortError::Protocol(e.to_string()))?;
        let r = async {
            write_line(&self.stdin, &line).await?;
            let l = read_line(&mut self.stdout).await?.ok_or_else(|| PortError::Io("the helper ended".into()))?;
            let reply: OpReply = serde_json::from_str(&l).map_err(|e| PortError::Protocol(e.to_string()))?;
            if reply.n != n {
                return Err(PortError::Protocol(format!("reply {} for op {n}", reply.n)));
            }
            Ok(reply)
        };
        let out = match tokio::time::timeout(self.op_timeout, r).await {
            Err(_) => Err(PortError::OpTimeout),
            Ok(r) => r,
        };
        if out.is_err() {
            // The lease is over: stop the helper so the daemon gets its loop back.
            self.dead = true;
            let _ = self.child.start_kill();
        }
        out
    }
}

impl Lease for HelperLease {
    fn op(&mut self, op: Op) -> BoxFut<'_, Result<OpReply, PortError>> {
        Box::pin(self.op_inner(op))
    }

    fn bye(mut self: Box<Self>) -> BoxFut<'static, ()> {
        Box::pin(async move {
            if !self.dead {
                self.op_timeout = Duration::from_secs(5);
                let _ = self.op_inner(Op::Bye).await;
            }
            if tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await.is_err() {
                let _ = self.child.start_kill();
            }
        })
    }
}
