//! The set of connected dashboards, and the fan-out to them.

use std::collections::HashMap;

use axum::extract::ws::Utf8Bytes;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::types::WsEvent;

/// Every connected client's outbox. A client's socket task drains its
/// receiver; dropping the hub's sender closes that client.
#[derive(Default)]
pub struct WsHub {
    clients: HashMap<u64, UnboundedSender<Utf8Bytes>>,
    next_id: u64,
}

impl WsHub {
    /// Register a client. `first` is queued ahead of anything broadcast after
    /// this call — the snapshot, so a client never sees an update before it.
    pub fn connect(&mut self, first: &WsEvent) -> (u64, UnboundedReceiver<Utf8Bytes>) {
        let (tx, rx) = unbounded_channel();
        let _ = tx.send(encode(first));
        let id = self.next_id;
        self.next_id += 1;
        self.clients.insert(id, tx);
        log::info!("[WS] client connected (total: {})", self.clients.len());
        (id, rx)
    }

    pub fn disconnect(&mut self, id: u64) {
        if self.clients.remove(&id).is_some() {
            log::info!("[WS] client disconnected (total: {})", self.clients.len());
        }
    }

    /// Close every client (their receivers end once drained).
    pub fn disconnect_all(&mut self) {
        self.clients.clear();
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn broadcast(&self, event: &WsEvent) {
        if self.clients.is_empty() {
            return;
        }
        let data = encode(event);
        for client in self.clients.values() {
            let _ = client.send(data.clone());
        }
    }
}

fn encode(event: &WsEvent) -> Utf8Bytes {
    // Serialising our own types cannot fail: no maps with non-string keys, no
    // fallible `Serialize` impls.
    Utf8Bytes::from(serde_json::to_string(event).unwrap_or_default())
}
