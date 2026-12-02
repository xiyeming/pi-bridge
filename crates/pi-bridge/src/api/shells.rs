//! `/api/session/{id}/shell` + `/api/shell*` — see `crate::shells` for the design.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::shells::{ShellEntry, ShellStatus};
use crate::state::AppState;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(serde::Deserialize)]
pub struct LocationQuery {
    #[serde(rename = "location[directory]")]
    location: Option<String>,
    cursor: Option<u64>,
}

/// `POST /api/session/{id}/shell {command, id?}` — admit a `!command`: run pi's `bash` on the
/// session's child in the background, answer at once (the desktop's write waits 15 s at most).
pub async fn start(State(state): State<Arc<AppState>>, Path(id): Path<String>, body: Json<Value>) -> Response {
    let Some(command) = body.get("command").and_then(|c| c.as_str()).filter(|c| !c.trim().is_empty()).map(str::to_owned) else {
        return api_error(StatusCode::BAD_REQUEST, "a shell needs a command");
    };
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Ok(meta) = session.meta.lock().map(|m| m.clone()) else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned");
    };
    if meta.parent.is_some() {
        return api_error(StatusCode::CONFLICT, "a subagent's session takes no direct input");
    }
    let pi = match session.ensure_live().await {
        Ok(pi) => pi,
        Err(e) => return api_error(StatusCode::BAD_GATEWAY, e),
    };
    // The desktop mints the transcript message id itself (`Write::Shell`); the shell gets its own.
    let msg_id = body.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| crate::session::message_id_at(now_ms()));
    let shell_id = format!("sh_{}", uuid::Uuid::new_v4().simple());
    let entry = state.shells.insert(ShellEntry {
        id: shell_id.clone(),
        session: id.clone(),
        directory: meta.directory.clone(),
        command: command.clone(),
        started_ms: now_ms(),
        status: ShellStatus::Running,
        exit: None,
        output: String::new(),
        truncated: false,
    });
    state.registry.hub.publish("shell.created", json!({
        "info": entry.lock().map(|e| e.info_json()).unwrap_or(Value::Null),
        "location": { "directory": meta.directory },
    }));

    let st = state.clone();
    let (sid, directory, spawned_shell_id) = (id.clone(), meta.directory.clone(), shell_id.clone());
    tokio::spawn(async move {
        // Interactive commands can run long (builds, tests): cap generously, not at 20 s.
        let resp = pi
            .request_with_timeout(json!({ "type": "bash", "command": command }), std::time::Duration::from_secs(600))
            .await;
        let completed = now_ms();
        let shell_id = spawned_shell_id;
        let (status, exit, output, truncated) = match &resp {
            Ok(r) if r.success => {
                let data = &r.data;
                let exit = data.get("exitCode").and_then(|c| c.as_i64());
                let output = data.get("output").and_then(|o| o.as_str()).unwrap_or("").to_owned();
                let truncated = data.get("truncated").and_then(|t| t.as_bool()).unwrap_or(false);
                (ShellStatus::Exited, exit, output, truncated)
            }
            Ok(r) => (ShellStatus::Exited, Some(-1), format!("bash failed: {}", r.error.clone().unwrap_or_else(|| "unknown".into())), false),
            Err(e) => (ShellStatus::Timeout, None, format!("bash did not finish: {e}"), false),
        };
        if let Ok(mut e) = entry.lock() {
            e.status = status;
            e.exit = exit;
            e.output = output.clone();
            e.truncated = truncated;
        }
        // The transcript's shell note (`model/parse.rs:151` + `tool::shell_step`).
        if let Some(session) = st.registry.session(&sid)
            && let Ok(mut mirror) = session.mirror.lock()
        {
            let created = entry.lock().map(|e| e.started_ms).unwrap_or(completed);
            mirror.messages.push(json!({
                "id": msg_id,
                "type": "shell",
                "command": command,
                "status": match status { ShellStatus::Timeout => "timeout", _ => "exited" },
                "exit": exit,
                "shellID": shell_id,
                "output": { "output": output, "truncated": truncated },
                "time": { "created": created, "completed": completed },
            }));
        }
        st.registry.persist_mirror(&sid);
        st.registry.hub.publish("shell.exited", json!({ "id": shell_id }));
        // Live timeline feedback: the finished-shell notice (`model/notice.rs` — description =
        // the command, `metadata.exit` decides failed styling). Refetches show the shell
        // message above instead; the notice is not persisted.
        let failed = truncated_timeout_or_nonzero(status, exit);
        st.registry.hub.publish("session.synthetic", json!({
            "sessionID": sid,
            "id": format!("{msg_id}_notice"),
            "text": "",
            "description": command,
            "metadata": {
                "source": "shell",
                "state": if failed { "error" } else { "completed" },
                "exit": exit,
                "shellID": shell_id,
            },
        }));
        let _ = directory;
    });

    (StatusCode::OK, Json(json!({ "data": { "id": shell_id } }))).into_response()
}

fn truncated_timeout_or_nonzero(status: ShellStatus, exit: Option<i64>) -> bool {
    status == ShellStatus::Timeout || exit.is_some_and(|e| e != 0)
}

/// `GET /api/shell?location[directory]=…` — the capsule's list (running first-class; the
/// desktop filters `status == "running"` itself).
pub async fn list(State(state): State<Arc<AppState>>, Query(q): Query<LocationQuery>) -> Json<Value> {
    let directory = q.location.unwrap_or_else(|| state.default_project.directory.clone());
    Json(json!({ "location": { "directory": directory }, "data": state.shells.list(&directory) }))
}

/// `GET /api/shell/{id}?location[directory]=…`
pub async fn info(State(state): State<Arc<AppState>>, Path(id): Path<String>, Query(q): Query<LocationQuery>) -> Response {
    match state.shells.get(&id).and_then(|s| s.lock().ok().map(|e| (e.info_json(), e.directory.clone()))) {
        Some((info, directory)) => {
            let directory = q.location.unwrap_or(directory);
            (StatusCode::OK, Json(json!({ "location": { "directory": directory }, "data": info }))).into_response()
        }
        None => api_error(StatusCode::NOT_FOUND, "no such shell"),
    }
}

/// `GET /api/shell/{id}/output?cursor=N` — paged reads (`ShellOutputOutput.data`:
/// `{output, cursor, size}`, cursor = byte offset for the next read).
pub async fn output(State(state): State<Arc<AppState>>, Path(id): Path<String>, Query(q): Query<LocationQuery>) -> Response {
    let Some(entry) = state.shells.get(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such shell");
    };
    let Ok(entry) = entry.lock() else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "shell poisoned");
    };
    let from = q.cursor.unwrap_or(0).min(entry.output.len() as u64) as usize;
    // Never split a UTF-8 boundary: walk back to one.
    let mut from = from;
    while from > 0 && !entry.output.is_char_boundary(from) {
        from -= 1;
    }
    Json(json!({ "data": {
        "output": &entry.output[from..],
        "cursor": entry.output.len() as u64,
        "size": entry.output.len() as u64,
    }}))
    .into_response()
}

/// `DELETE /api/shell/{id}` — pi's RPC can't cancel one bash without aborting the child, so a
/// stop is honestly refused (the capsule keeps showing the shell until it exits).
pub async fn stop(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.shells.get(&id) {
        Some(_) => api_error(StatusCode::NOT_IMPLEMENTED, "stopping one shell is not supported; interrupt the session instead"),
        None => api_error(StatusCode::NOT_FOUND, "no such shell"),
    }
}

fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}
