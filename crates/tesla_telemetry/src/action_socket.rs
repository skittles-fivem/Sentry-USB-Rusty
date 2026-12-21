//! Root-only IPC for running one-shot BLE actions through the telemetry
//! daemon's existing `PersistentSession`. Clients fall back to direct BLE when
//! the socket is unavailable.
//!
//! Line-delimited protocol:
//! ```text
//!   client → server : "<verb>\n"
//!   server → client : "OK\n"  or  "OK <payload>\n"  or  "ERR <message>\n"
//! ```
//!
//! Action verbs:
//!   `wake`, `sentry-on`, `sentry-off`, `charge-port-open`,
//!   `charge-port-close`, `keep-accessory-on`, `keep-accessory-off`,
//!   `charge-start`, `charge-stop`, `set-charging-amps:<n>`,
//!   `set-charge-limit:<n>`, `climate-on`, `climate-off`,
//!   `climate-set-temp:<celsius>`,
//!   `precondition-max-on`, `precondition-max-off`,
//!   `manual-precondition-start`, `manual-precondition-stop`,
//!   `charge-schedule-add:<json>`, `charge-schedule-remove:<id>`,
//!   `precondition-schedule-add:<json>`, `precondition-schedule-remove:<id>`,
//!   `wake-if-asleep`, `sentry-ensure` (keep-awake helpers, see
//!   `sentryusb_tesla_ble::command`),
//!   `session-info`, `drive-state`, `sentry-state`, `sleep-state`,
//!   `schedules`, `schedules-wake` (JSON reply),
//!   `pair` (Owner), `pair-driver` (experimental Driver).
//!
//! `session-info` returns pairing status; `drive-state` returns `P`, `R`, `N`,
//! or `D`; `sentry-state` returns `Off` or `On`; `sleep-state` returns `Awake`
//! or `Asleep` (from the body controller, without waking the car). Unknown
//! state fails.
//! Every action's reply is checked; a refused command answers
//! `ERR car refused the command: <reason>`. `manual-precondition-start` may
//! answer `OK manual_precon_status=<Idle|Heating|KeepHot>`.
//! The socket is mode 0600.
//!
//! A client keeps its end open until the reply arrives: closing it (or
//! being killed) withdraws the request, and a request whose client is gone
//! or whose 60 s wait ran out is dropped without reaching the car.
//!
//! A first line `carlink-lease` instead starts a car-control lease
//! (`sentryusb_tesla_ble::carlink::lease`): the connection is handed to the
//! main loop, which answers `{"lease":"ok"|"err",…}` and then serves only
//! that connection's ops, with no sampler tick in between, until `bye`, end
//! of input, 10 s idle or 150 s in all. A `{"op":"cancel"}` line takes effect
//! at once, even while an op waits on the car.

use std::time::Duration;

use anyhow::{Context, Result};
use sentryusb_tesla_ble::actions::{self, ActionPayload};
use sentryusb_tesla_ble::carlink::lease;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

/// Socket path, removed and recreated on daemon startup.
pub const SOCKET_PATH: &str = "/tmp/sentryusb-telemetry.sock";

/// How long a client waits for the daemon's reply before it is told
/// `ERR daemon did not respond within 60s` (and the request is withdrawn).
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// IPC request. An empty success payload produces a bare `OK` response.
pub struct ActionRequest {
    pub verb: String,
    pub reply: oneshot::Sender<Result<String>>,
}

impl ActionRequest {
    /// True once nobody waits for the reply any more: the client closed
    /// the connection, was killed, or got `ERR daemon did not respond
    /// within 60s`. Such a request must not be sent to the car.
    pub fn caller_gone(&self) -> bool {
        self.reply.is_closed()
    }
}

/// One car-control lease: the connection, handed to the main loop.
pub struct LeaseRequest {
    pub reader: BufReader<OwnedReadHalf>,
    pub writer: OwnedWriteHalf,
}

/// Spawns the mode-0600 listener and forwards one request per connection.
pub fn spawn(action_tx: mpsc::Sender<ActionRequest>, lease_tx: mpsc::Sender<LeaseRequest>) {
    // `UnixListener::bind` refuses stale paths.
    let _ = std::fs::remove_file(SOCKET_PATH);

    let listener = match UnixListener::bind(SOCKET_PATH) {
        Ok(l) => l,
        Err(e) => {
            warn!(
                "could not bind {} — keep-awake IPC unavailable, ble-action will fall back to direct BLE: {}",
                SOCKET_PATH, e
            );
            return;
        }
    };

    // Both peers run as root; other processes must not issue BLE actions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(
            SOCKET_PATH,
            std::fs::Permissions::from_mode(0o600),
        ) {
            warn!("could not chmod {} to 0600: {}", SOCKET_PATH, e);
        }
    }

    info!(
        "action socket listening at {} (BLE actions via IPC enabled)",
        SOCKET_PATH
    );

    tokio::spawn(async move {
        loop {
            let (stream, _peer) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    warn!("action socket accept() failed: {}", e);
                    // Avoid a busy loop on persistent accept failures.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let tx = action_tx.clone();
            let ltx = lease_tx.clone();
            tokio::spawn(handle_connection(stream, tx, ltx));
        }
    });
}

/// Reads one verb, forwards it, writes one reply, and closes.
async fn handle_connection(
    stream: UnixStream,
    action_tx: mpsc::Sender<ActionRequest>,
    lease_tx: mpsc::Sender<LeaseRequest>,
) {
    if let Err(e) = process(stream, action_tx, lease_tx).await {
        debug!("action socket connection ended: {:#}", e);
    }
}

async fn process(
    stream: UnixStream,
    action_tx: mpsc::Sender<ActionRequest>,
    lease_tx: mpsc::Sender<LeaseRequest>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // One request per connection.
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .context("read verb from client")?;
    let verb = line.trim().to_string();
    if verb == lease::LEASE_VERB {
        if let Err(e) = lease_tx.send(LeaseRequest { reader, writer: write_half }).await {
            // The main loop is gone (shutting down): say so on the lease's
            // first line.
            let mut req = e.0;
            let start = lease::LeaseStart::Err { kind: "other".into(), msg: "the daemon is shutting down".into() };
            let line = format!("{}\n", serde_json::to_string(&start)?);
            let _ = req.writer.write_all(line.as_bytes()).await;
        }
        return Ok(());
    }
    if verb.is_empty() {
        let _ = write_half.write_all(b"ERR empty verb\n").await;
        return Ok(());
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    if let Err(e) = action_tx
        .send(ActionRequest {
            verb: verb.clone(),
            reply: reply_tx,
        })
        .await
    {
        let msg = format!("ERR submit failed: {}\n", e);
        let _ = write_half.write_all(msg.as_bytes()).await;
        return Ok(());
    }

    // Covers cold scan, connection, handshake, and action setup. If the
    // client goes away first (killed by its own timeout, or exited), stop
    // waiting at once. Either way `reply_rx` is dropped here, so the
    // request's `reply` reads as closed and the main loop drops it
    // without sending anything to the car (`handle_action_request`): a
    // command its caller already reported as failed must not run later.
    let response = tokio::select! {
        r = tokio::time::timeout(REPLY_TIMEOUT, reply_rx) => match r {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "daemon dropped the reply channel (probably mid-shutdown)"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "daemon did not respond within 60s"
            )),
        },
        _ = client_gone(&mut reader) => {
            debug!("action socket: client for {} went away before the reply; request withdrawn", verb);
            return Ok(());
        }
    };

    match response {
        Ok(payload) => {
            // Empty payloads produce bare `OK`; query payloads follow it.
            let line = if payload.is_empty() {
                "OK\n".to_string()
            } else {
                format!("OK {}\n", payload)
            };
            let _ = write_half.write_all(line.as_bytes()).await;
        }
        Err(e) => {
            // Keep line-delimited errors on one line.
            let msg = format!("ERR {:#}\n", e).replace('\n', " ");
            let msg = format!("{}\n", msg.trim_end());
            let _ = write_half.write_all(msg.as_bytes()).await;
        }
    }
    Ok(())
}

/// Resolves once the client has closed its end (or the read fails). The
/// protocol is one line per connection, so anything after the verb is
/// ignored; only end of input matters.
async fn client_gone(reader: &mut BufReader<OwnedReadHalf>) {
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Converts a wire verb to its typed action payload.
pub fn parse_verb(verb: &str) -> Result<ActionPayload> {
    actions::parse_verb(verb)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A client that goes away before the reply withdraws its request: the
    // queued request's reply reads as closed at once, not after 60 s, so
    // the main loop drops it instead of sending it to the car later.
    #[tokio::test]
    async fn client_going_away_withdraws_the_queued_request() {
        let (action_tx, mut action_rx) = mpsc::channel::<ActionRequest>(8);
        let (lease_tx, _lease_rx) = mpsc::channel::<LeaseRequest>(1);
        let (server, client) = UnixStream::pair().unwrap();
        let task = tokio::spawn(process(server, action_tx, lease_tx));

        let (client_read, mut client_write) = client.into_split();
        client_write.write_all(b"charge-port-open\n").await.unwrap();
        let req = tokio::time::timeout(Duration::from_secs(5), action_rx.recv())
            .await
            .expect("request queued")
            .expect("a request");
        assert_eq!(req.verb, "charge-port-open");
        assert!(!req.caller_gone(), "the client still waits");

        // The client is killed (both halves closed) while the request is
        // still queued behind a long tick.
        drop(client_write);
        drop(client_read);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("process returns once the client is gone")
            .unwrap()
            .unwrap();
        assert!(req.caller_gone(), "the withdrawn request must read as closed");
    }

    // A client that keeps waiting gets the reply as before.
    #[tokio::test]
    async fn waiting_client_gets_the_reply() {
        let (action_tx, mut action_rx) = mpsc::channel::<ActionRequest>(8);
        let (lease_tx, _lease_rx) = mpsc::channel::<LeaseRequest>(1);
        let (server, client) = UnixStream::pair().unwrap();
        tokio::spawn(process(server, action_tx, lease_tx));

        let (client_read, mut client_write) = client.into_split();
        client_write.write_all(b"sentry-state\n").await.unwrap();
        let req = action_rx.recv().await.expect("a request");
        req.reply.send(Ok("On".into())).unwrap();
        let mut line = String::new();
        BufReader::new(client_read).read_line(&mut line).await.unwrap();
        assert_eq!(line, "OK On\n");
    }
}
