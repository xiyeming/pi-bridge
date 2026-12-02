//! `/api/experimental/automation*` (the desktop's Automations surface, which only polls and
//! pauses/resumes/deletes) + `/internal/automation` (the injected extension's tool callback —
//! how the model creates automations from a `/automation` request).

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::automation::Status;
use crate::state::AppState;

#[derive(serde::Deserialize)]
pub struct ListQuery {
    directory: Option<String>,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
}

/// `GET /api/experimental/automation[?directory=|sessionID=]`
pub async fn list(State(state): State<Arc<AppState>>, Query(q): Query<ListQuery>) -> Json<Value> {
    Json(json!({ "data": state.automations.list(q.directory.as_deref(), q.session_id.as_deref()) }))
}

/// `POST /api/experimental/automation` — direct creation (the extension's tool path goes
/// through `/internal/automation`, same validation).
pub async fn create(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    create_inner(&state, &body)
}

fn create_inner(state: &AppState, body: &Value) -> Response {
    let Some(name) = body.get("name").and_then(|n| n.as_str()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    };
    let Some(trigger) = body.get("trigger").filter(|t| t.is_object()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "trigger is required");
    };
    let Some(action) = body.get("action").filter(|a| a.is_object()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "action is required");
    };
    // Where it runs: an explicit directory, else the named session's, else the default project.
    let session_id = body.get("sessionID").and_then(|s| s.as_str()).filter(|s| !s.is_empty()).map(str::to_owned);
    let directory = body
        .get("directory")
        .and_then(|d| d.as_str())
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            session_id.as_deref().and_then(|sid| {
                state.registry.session(sid).and_then(|s| s.meta.lock().ok().map(|m| m.directory.clone()))
            })
        })
        .unwrap_or_else(|| state.default_project.directory.clone());
    let project_id = state.projects.resolve(&directory).id;
    let expires = body.get("expires").and_then(|e| {
        e.as_i64().or_else(|| crate::automation::parse_at(e.as_str()?, "UTC"))
    });
    match state.automations.create(name, &directory, session_id, project_id, trigger.clone(), action.clone(), expires) {
        Ok(info) => (StatusCode::OK, Json(json!({ "data": info }))).into_response(),
        Err(reason) => api_error(StatusCode::UNPROCESSABLE_ENTITY, reason),
    }
}

/// `GET /api/experimental/automation/{id}`
pub async fn get_one(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.automations.get(&id) {
        Some(info) => (StatusCode::OK, Json(json!({ "data": info }))).into_response(),
        None => api_error(StatusCode::NOT_FOUND, "no such automation"),
    }
}

/// `DELETE /api/experimental/automation/{id}` — 204, idempotent enough for the desktop's toast.
pub async fn remove(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    state.automations.delete(&id);
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/experimental/automation/{id}/pause` / `/resume`
pub async fn pause(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    set_status(&state, &id, Status::Paused)
}

pub async fn resume(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    set_status(&state, &id, Status::Active)
}

fn set_status(state: &AppState, id: &str, status: Status) -> Response {
    match state.automations.set_status(id, status) {
        Some(info) => (StatusCode::OK, Json(json!({ "data": info }))).into_response(),
        None => api_error(StatusCode::NOT_FOUND, "no such automation"),
    }
}

/// `POST /internal/automation` — the extension's tool callback (Bearer = the bridge password,
/// same trust as `/internal/permission`). Body: `{op, sessionID?, args}`.
pub async fn internal(State(state): State<Arc<AppState>>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    let ok = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|t| t.trim() == state.password)
        .unwrap_or(false);
    if !ok {
        return api_error(StatusCode::UNAUTHORIZED, "bad internal token");
    }
    let args = body.get("args").cloned().unwrap_or(json!({}));
    match body.get("op").and_then(|o| o.as_str()) {
        Some("create") => {
            // The tool names the calling session; its directory is the default project for the
            // automation unless the model says otherwise.
            let mut create_body = args;
            if create_body.get("sessionID").is_none()
                && let Some(sid) = body.get("sessionID").and_then(|s| s.as_str())
            {
                create_body["sessionID"] = json!(sid);
            }
            create_inner(&state, &create_body)
        }
        Some("list") => {
            let directory = args.get("directory").and_then(|d| d.as_str());
            let session = args.get("sessionID").and_then(|s| s.as_str());
            Json(json!({ "data": state.automations.list(directory, session) })).into_response()
        }
        Some("pause") | Some("resume") => {
            let Some(id) = args.get("id").and_then(|i| i.as_str()) else {
                return api_error(StatusCode::UNPROCESSABLE_ENTITY, "id is required");
            };
            set_status(&state, id, if body["op"] == "pause" { Status::Paused } else { Status::Active })
        }
        Some("delete") => {
            let Some(id) = args.get("id").and_then(|i| i.as_str()) else {
                return api_error(StatusCode::UNPROCESSABLE_ENTITY, "id is required");
            };
            if state.automations.delete(id) {
                (StatusCode::OK, Json(json!({ "deleted": true }))).into_response()
            } else {
                api_error(StatusCode::NOT_FOUND, "no such automation")
            }
        }
        other => api_error(StatusCode::UNPROCESSABLE_ENTITY, format!("unknown op {other:?}")),
    }
}

fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}
