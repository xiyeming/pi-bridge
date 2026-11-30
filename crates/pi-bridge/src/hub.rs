//! The event hub: broadcasts SSE records to every connected `/api/event` reader.
//!
//! The wire format is the one opencode-kit's `event_line` parses: one
//! `data: {"type": "<event-type>", "data": {...}}` JSON object per SSE event. `server.connected`
//! is the handshake the client waits for; `server.heartbeat` is parsed and dropped, and exists
//! so no reader sits idle past the client's 25 s per-read timeout.

use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Clone)]
pub struct Hub {
    tx: broadcast::Sender<serde_json::Value>,
}

impl Hub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        Hub { tx }
    }

    pub fn subscribe(&self) -> BroadcastStream<serde_json::Value> {
        BroadcastStream::new(self.tx.subscribe())
    }

    /// Publish one event; the record gains no extra envelope here, `ty`/`data` go out as-is.
    pub fn publish(&self, ty: &str, data: serde_json::Value) {
        let _ = self.tx.send(serde_json::json!({ "type": ty, "data": data }));
    }

    /// Publish with a top-level record `id` (execution events: the desktop copies it for dedup,
    /// and `notice.rs apply_idle` reads `data.eventID` to mint the idle marker).
    pub fn publish_with_id(&self, ty: &str, data: serde_json::Value, id: String) {
        let _ = self.tx.send(serde_json::json!({ "type": ty, "id": id, "data": data }));
    }

    /// The per-connection handshake record (`server.connected`), ready to serialize.
    pub fn handshake(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "server.connected",
            "data": {
                "bridge": "pi-bridge",
            }
        })
    }
}
