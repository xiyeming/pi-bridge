//! `GET /api/event` — the SSE stream that is the desktop's main heartbeat.
//!
//! Contract (from `crates/opencode-kit/src/client.rs:693` `events()`):
//! - `200` with `Content-Type: text/event-stream` (anything else is NotOpenCode);
//! - each record is one `data: {json}` line; the client ignores blank lines and comments;
//! - the first record must be `{"type":"server.connected",…}` — that completes the
//!   handshake and flips the link state machine to Ready;
//! - `server.heartbeat` records are parsed and dropped — sent every 10 s so no reader sits
//!   idle past the client's 25 s per-read timeout (axum's KeepAlive comment is back-up).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::State,
    response::sse::{Event as SseEvent, KeepAlive, Sse},
};
use futures::Stream;
use futures::StreamExt;

use crate::state::AppState;

/// Decrements the live-stream count when the SSE stream itself is dropped. The guard must
/// live INSIDE the stream (not in the handler — the handler returns before the stream ends,
/// and a handler-local guard decrements immediately, leaving the count always zero).
struct StreamGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub async fn events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    state.active_streams.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    state.ever_connected.store(true, std::sync::atomic::Ordering::Relaxed);
    let guard = StreamGuard(state.active_streams.clone());
    let handshake = serde_json::to_string(&state.registry.hub.handshake()).unwrap_or_default();
    let records = state.registry.hub.subscribe();
    let mut shutdown = state.shutdown.clone();
    let mut sse_epoch = state.sse_epoch_rx.clone();

    let stream = futures::stream::once(async move { handshake_event(handshake) }).chain(
        records.filter_map(|item| async move {
            match item {
                Ok(record) => Some(record_event(record)),
                // A slow reader lagged the broadcast: skip what it missed, keep the stream.
                Err(_lagged) => None,
            }
        }),
    )
    .take_until(async move {
        // Bridge shutdown, or a deliberate reconnect nudge (session delete): end the stream
        // so the desktop reconnects and its health cycle refreshes cached session lists.
        // `guard` is captured here: it decrements the live count exactly when the stream ends.
        let _guard = guard;
        tokio::select! {
            _ = shutdown.wait_for(|v| *v) => {}
            _ = sse_epoch.changed() => {}
        }
    });

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

fn handshake_event(json: String) -> Result<SseEvent, Infallible> {
    Ok(SseEvent::default().data(json))
}

fn record_event(record: serde_json::Value) -> Result<SseEvent, Infallible> {
    Ok(SseEvent::default().data(record.to_string()))
}
