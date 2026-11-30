//! Persistent-pty REST + WebSocket endpoints.
//!
//! REST (`crates/opencode-kit/src/persistent_pty.rs`):
//! - `GET  /api/experimental/session/{sid}/terminal` → `[PersistentPtyInfo]`
//! - `POST /api/experimental/session/{sid}/terminal` `{args,title,env,cwd?,command?,size?}` → info
//! - `PUT  /api/experimental/persistent-pty/{id}` `{title}` → info
//! - `DELETE /api/experimental/persistent-pty/{id}`
//! - `GET  /api/experimental/persistent-pty/{id}/snapshot` → `{data:{info,checkpoint}}`
//! - `POST /api/experimental/persistent-pty/{id}/connect-token` (x-opencode-ticket: 1) → `{data:{ticket}}`
//!
//! WS `GET /api/experimental/persistent-pty/{id}/connect?ticket=&cursor=&attachment_id=&takeover|role=observer`:
//! attached → replay from cursor → replay_complete → live binary output; client frames
//! `[0x01][cols be][rows be][data]` / `[0x00][cols][rows]`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::pty::{PtyEvent, PtyStatus};
use crate::state::AppState;

/// `GET /api/experimental/session/{sid}/terminal`
pub async fn list_terminals(State(state): State<Arc<AppState>>, Path(sid): Path<String>) -> Response {
    let list: Vec<Value> = state.pty.list_for(&sid).iter().map(|p| p.info_json()).collect();
    Json(Value::Array(list)).into_response()
}

#[derive(serde::Deserialize)]
pub struct CreateBody {
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub size: Option<SizeBody>,
}

#[derive(serde::Deserialize)]
pub struct SizeBody {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

/// `POST /api/experimental/session/{sid}/terminal`
pub async fn create_terminal(
    State(state): State<Arc<AppState>>,
    Path(sid): Path<String>,
    Json(body): Json<CreateBody>,
) -> Response {
    let size = body
        .size
        .as_ref()
        .map(|s| (s.cols.unwrap_or(80).max(1), s.rows.unwrap_or(24).max(1)))
        .unwrap_or((80, 24));
    match state.pty.create(
        &sid,
        body.title.as_deref(),
        body.cwd.as_deref(),
        body.command.as_deref(),
        &body.args,
        &body.env,
        size,
    ) {
        Ok(pty) => (StatusCode::OK, Json(pty.info_json())).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct RenameBody {
    pub title: Option<String>,
}

/// `PUT /api/experimental/persistent-pty/{id}`
pub async fn rename_terminal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    let Some(pty) = state.pty.get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such terminal" }))).into_response();
    };
    pty.set_title(body.title.as_deref());
    Json(pty.info_json()).into_response()
}

/// `DELETE /api/experimental/persistent-pty/{id}`
pub async fn remove_terminal(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.pty.remove(&id) {
        (StatusCode::OK, Json(json!({}))).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(json!({ "error": "no such terminal" }))).into_response()
    }
}

/// `GET /api/experimental/persistent-pty/{id}/snapshot` — `head: 0` means the desktop replays
/// the whole history from byte 0, so the checkpoint stays empty.
pub async fn snapshot(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(pty) = state.pty.get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such terminal" }))).into_response();
    };
    Json(json!({ "data": { "info": pty.info_json(), "checkpoint": "" } })).into_response()
}

/// `POST /api/experimental/persistent-pty/{id}/connect-token`
pub async fn connect_token(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.pty.mint_ticket(&id) {
        Some(ticket) => (StatusCode::OK, Json(json!({ "data": { "ticket": ticket } }))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such terminal" }))).into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct ConnectQuery {
    pub ticket: Option<String>,
    pub cursor: Option<i64>,
    #[serde(rename = "attachment_id")]
    pub attachment_id: Option<String>,
    pub role: Option<String>,
    #[allow(dead_code)] // the desktop sends takeover=true for controllers; role covers it
    pub takeover: Option<String>,
}

/// `GET /api/experimental/persistent-pty/{id}/connect` — the WebSocket upgrade.
pub async fn connect(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<ConnectQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(ticket) = q.ticket.as_deref() else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "missing ticket" }))).into_response();
    };
    let Some(pty_id) = state.pty.redeem_ticket(ticket) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid ticket" }))).into_response();
    };
    if pty_id != id {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "ticket/terminal mismatch" }))).into_response();
    }
    let Some(pty) = state.pty.get(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such terminal" }))).into_response();
    };
    let cursor = q.cursor.unwrap_or(0).max(0) as usize;
    let controller = q.role.as_deref() != Some("observer");
    let attachment_id = q.attachment_id.clone().unwrap_or_default();
    ws.on_upgrade(move |socket| run_attachment(socket, pty, cursor, controller, attachment_id))
}

async fn run_attachment(
    mut socket: WebSocket,
    pty: Arc<crate::pty::Pty>,
    cursor: usize,
    controller: bool,
    attachment_id: String,
) {
    let (cols, rows) = pty.info_json()["size"]
        .as_object()
        .map(|s| {
            (
                s.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16,
                s.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16,
            )
        })
        .unwrap_or((80, 24));

    // attached: role, input protocol, the terminal's size and title.
    let attached = json!({
        "type": "attached",
        "role": if controller { "controller" } else { "observer" },
        "inputProtocol": 1,
        "info": { "size": { "cols": cols, "rows": rows }, "title": pty.title() },
        "attachmentID": attachment_id,
    });
    if socket.send(Message::Text(attached.to_string().into())).await.is_err() {
        return;
    }

    // Replay history from the cursor, then mark it complete.
    let replay = pty.output_from(cursor);
    if !replay.is_empty() && socket.send(Message::Binary(replay.into())).await.is_err() {
        return;
    }
    if socket.send(Message::Text(json!({ "type": "replay_complete" }).to_string().into())).await.is_err() {
        return;
    }

    // An already-exited terminal says so and closes (4404 = gone).
    if let PtyStatus::Exited(code) = pty.status() {
        let _ = socket.send(Message::Text(json!({ "type": "exited", "exitCode": code }).to_string().into())).await;
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    let mut events = pty.subscribe();
    let mut last_title = pty.title();
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(PtyEvent::Output(chunk)) => {
                        // A title change rides the same nudge; check it before the bytes.
                        let title = pty.title();
                        if title != last_title {
                            last_title = title.clone();
                            let msg = json!({ "type": "title_changed", "title": title });
                            if socket.send(Message::Text(msg.to_string().into())).await.is_err() { return; }
                        }
                        if !chunk.is_empty() && socket.send(Message::Binary(chunk.into())).await.is_err() {
                            return;
                        }
                    }
                    Ok(PtyEvent::Exited(code)) => {
                        let _ = socket.send(Message::Text(json!({ "type": "exited", "exitCode": code }).to_string().into())).await;
                        let _ = socket.send(Message::Close(None)).await;
                        return;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Binary(frame))) => {
                        if frame.len() >= 5 {
                            let cols = u16::from_be_bytes([frame[1], frame[2]]);
                            let rows = u16::from_be_bytes([frame[3], frame[4]]);
                            pty.resize(cols, rows);
                            if frame[0] == 0x01 && frame.len() > 5 {
                                pty.write_input(&frame[5..]);
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => return,
                }
            }
        }
    }
}
