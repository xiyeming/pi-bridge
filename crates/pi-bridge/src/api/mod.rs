//! The M0 API surface: what the desktop touches between launch and "connected", plus the
//! graceful-degradation contract (unimplemented `/api/*` answers 404/501, which opencode-kit
//! reads as "endpoint unsupported" — `is_{automation,job,plugin}_endpoint_unsupported`).

mod events;

use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;

use crate::auth;
use crate::state::AppState;

pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/info", get(info))
        .route("/api/event", get(events::events))
        .route("/api/project", get(projects))
        .route("/api/location", get(location))
        .route("/api/location/reload", post(location_reload))
        .route("/api/session", get(sessions).post(create_session))
        .route("/api/session/active", get(active_session))
        .route("/api/config", get(config))
        .fallback(not_implemented)
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth))
        .with_state(state);
    Router::new().merge(api)
}

/// `ServerInfo::from_json` requires `version` (string); `pid`, `hostname`, `urls`,
/// `paths.tmp` and `capabilities.persistentPty` are optional but shape the desktop's behavior.
async fn info(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({
        "version": format!("pi-bridge/{} (pi backend lands in M1)", state.version),
        "pid": std::process::id(),
        "hostname": state.hostname,
        "urls": [state.base_url()],
        "paths": { "tmp": state.tmp_dir.display().to_string() },
        "capabilities": { "persistentPty": false },
    }))
}

async fn projects(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!([state.project.project_json()]))
}

async fn location(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(state.project.location_json())
}

async fn location_reload(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(state.project.location_json())
}

/// Startup read (`/api/session?limit=…`). An empty list is a valid page.
async fn sessions() -> Json<serde_json::Value> {
    Json(json!([]))
}

/// No session to resume in M0; 404 reads as "none active".
async fn active_session() -> Response {
    api_error(StatusCode::NOT_FOUND, "no active session")
}

async fn create_session() -> Response {
    api_error(StatusCode::NOT_IMPLEMENTED, "session spawning (pi RPC child) lands in M1")
}

/// `/api/config` — minimal object until M1 fills providers/models from `get_available_models`.
async fn config() -> Json<serde_json::Value> {
    Json(json!({}))
}

/// Every `/api/*` route we have not implemented answers 404: exactly the status set the
/// desktop treats as "this server does not expose it" (404 | 405 | 501).
async fn not_implemented() -> Response {
    api_error(StatusCode::NOT_FOUND, "not implemented by pi-bridge (M0)")
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
