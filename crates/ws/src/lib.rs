use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::Serialize;
use tokio::sync::{broadcast, Notify};
use tracing::{debug, warn};

/// A broadcast message sent to all connected WebSocket clients.
#[derive(Debug, Clone, Serialize)]
pub struct Message {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub data: serde_json::Value,
}

/// WebSocket hub for broadcasting messages to all connected clients.
///
/// Uses `tokio::sync::broadcast` internally — clients subscribe and receive
/// messages without the Go-style register/unregister channel dance.
#[derive(Clone)]
pub struct Hub {
    tx: broadcast::Sender<Vec<u8>>,
    client_count: Arc<AtomicUsize>,
    live_count: Arc<AtomicUsize>,
    connected: Arc<Notify>,
}

/// A connected client that wants the `live_status` pushes; counts until dropped.
pub struct LiveClient(Arc<AtomicUsize>);

impl Drop for LiveClient {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Hub {
    /// Creates a new Hub with a 256-message broadcast buffer.
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Hub {
            tx,
            client_count: Arc::new(AtomicUsize::new(0)),
            live_count: Arc::new(AtomicUsize::new(0)),
            connected: Arc::new(Notify::new()),
        }
    }

    /// True while at least one client wants `live_status`.
    pub fn has_live_clients(&self) -> bool {
        self.live_count.load(Ordering::Relaxed) > 0
    }

    /// Resolves after a live client connects, so it can be greeted with the
    /// current state. A connect with no one waiting is remembered once.
    pub async fn live_client_connected(&self) {
        self.connected.notified().await;
    }

    /// Counts a client, already subscribed so the greeting reaches it, as one
    /// that wants `live_status`.
    pub fn live_client(&self) -> LiveClient {
        self.live_count.fetch_add(1, Ordering::Relaxed);
        self.connected.notify_one();
        LiveClient(self.live_count.clone())
    }

    /// Broadcasts a typed message to all connected clients.
    pub fn broadcast(&self, msg_type: &str, data: impl Serialize) {
        // Skip the JSON serialize work entirely when nobody is listening.
        // `receiver_count` is the live count of `broadcast::Receiver` handles
        // owned by connected WS clients; it's the same source of truth the
        // `tx.send` below would use to decide deliverability, just observed
        // ahead of the encoding pass.
        if self.tx.receiver_count() == 0 {
            return;
        }
        let msg = Message {
            msg_type: msg_type.to_string(),
            data: match serde_json::to_value(data) {
                Ok(v) => v,
                Err(e) => {
                    warn!("failed to serialize broadcast message: {}", e);
                    return;
                }
            },
        };
        let bytes = match serde_json::to_vec(&msg) {
            Ok(b) => b,
            Err(e) => {
                warn!("failed to marshal broadcast message: {}", e);
                return;
            }
        };
        // Ignore send errors (no receivers = nobody to send to)
        let _ = self.tx.send(bytes);
    }

    /// Subscribe to receive broadcast messages. Returns a receiver that yields
    /// serialized JSON bytes for each broadcast.
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.client_count.fetch_add(1, Ordering::Relaxed);
        let count = self.client_count.load(Ordering::Relaxed);
        debug!("WebSocket client connected ({} total)", count);
        self.tx.subscribe()
    }

    /// Called when a client disconnects to track the count.
    pub fn client_disconnected(&self) {
        let prev = self.client_count.fetch_sub(1, Ordering::Relaxed);
        debug!("WebSocket client disconnected ({} total)", prev - 1);
    }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Hub;
    use std::time::Duration;

    #[tokio::test]
    async fn a_live_client_wakes_publishers_and_gets_the_greeting() {
        let hub = Hub::new();
        let mut rx = hub.subscribe();
        // A client that did not ask for it (the web UI) starts nothing.
        assert!(!hub.has_live_clients());
        assert!(tokio::time::timeout(Duration::from_millis(20), hub.live_client_connected()).await.is_err());

        let live = hub.live_client();
        assert!(hub.has_live_clients());
        // The connect was remembered even though nobody was waiting yet.
        tokio::time::timeout(Duration::from_secs(1), hub.live_client_connected())
            .await
            .expect("connect notification");

        hub.broadcast("live_status", serde_json::json!({"status": {}, "drive": {}}));
        let msg = rx.recv().await.unwrap();
        assert_eq!(msg, br#"{"type":"live_status","data":{"drive":{},"status":{}}}"#);

        drop(live);
        hub.client_disconnected();
        assert!(!hub.has_live_clients());
    }
}
