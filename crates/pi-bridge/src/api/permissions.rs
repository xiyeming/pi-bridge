//! The permission endpoints:
//! - `POST /internal/permission` — the injected pi extension asks (Bearer bridge password);
//!   the handler holds until the desktop user replies, then answers `{approve, reason}`;
//! - `GET /api/session/{id}/permission` — open requests (`parse_permission` shape);
//! - `POST /api/session/{id}/permission/{request}/reply` — `{"decision": "once"|"always"|"reject"}`.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{header::AUTHORIZATION, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::permissions::Decision;
use crate::state::AppState;

/// `POST /internal/permission` — held open until the desktop replies (or 10 minutes).
pub async fn internal_ask(State(state): State<Arc<AppState>>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    if !bearer_ok(&state, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "bad internal token");
    }
    let Some(session) = body.get("sessionId").and_then(|v| v.as_str()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "needs sessionId");
    };
    if state.registry.session(session).is_none() {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    }
    let call_id = body.get("callId").and_then(|v| v.as_str()).unwrap_or("");
    let tool = body.get("tool").and_then(|v| v.as_str()).unwrap_or("unknown");
    let input = body.get("input").cloned().unwrap_or(json!({}));

    let hub = state.registry.hub.clone();
    let ask_hub = hub.clone();
    let decision = state
        .permissions
        .ask(session, call_id, tool, input, &move |request_id, _tool, data| {
            ask_hub.publish_with_id("permission.asked", data, request_id.to_owned());
        })
        .await;

    match decision {
        Decision::Approve { .. } => (StatusCode::OK, Json(json!({ "approve": true }))).into_response(),
        Decision::Reject { reason } => {
            (StatusCode::OK, Json(json!({ "approve": false, "reason": reason }))).into_response()
        }
    }
}

/// `GET /api/session/{id}/permission` — open requests.
pub async fn pending(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    (StatusCode::OK, Json(Value::Array(state.permissions.pending_for(&id)))).into_response()
}

/// `POST /api/session/{id}/permission/{request}/reply` — `{"decision": …}`.
pub async fn reply(
    State(state): State<Arc<AppState>>,
    Path((id, request)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let decision = match body.get("decision").and_then(|v| v.as_str()) {
        Some("once") => Decision::Approve { always: false },
        Some("always") => Decision::Approve { always: true },
        Some("reject") => Decision::Reject { reason: "用户拒绝了该操作".into() },
        _ => return api_error(StatusCode::UNPROCESSABLE_ENTITY, "decision is once|always|reject"),
    };
    if !state.permissions.reply(&request, decision) {
        return api_error(StatusCode::NOT_FOUND, "no such pending permission");
    }
    state.registry.hub.publish(
        "permission.replied",
        json!({ "sessionID": id, "requestID": request, "decision": body.get("decision") }),
    );
    (StatusCode::OK, Json(json!({}))).into_response()
}

fn bearer_ok(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|t| t.trim() == state.password)
        .unwrap_or(false)
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
