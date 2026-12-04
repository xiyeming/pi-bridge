//! The M0 API surface: what the desktop touches between launch and "connected", plus the
//! graceful-degradation contract (unimplemented `/api/*` answers 404/501, which opencode-kit
//! reads as "endpoint unsupported" — `is_{automation,job,plugin}_endpoint_unsupported`).

mod events;
mod fs;
mod mcp;
mod permissions;
mod automations;
mod pty;
mod sessions;
mod shells;
mod vcs;

use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde_json::json;

use crate::auth;
use crate::state::AppState;

pub fn router(state: Arc<AppState>) -> Router {
    let log = std::env::var("PI_BRIDGE_LOG").ok().as_deref() == Some("1");
    let internal = Router::new()
        .route("/internal/permission", post(permissions::internal_ask))
        .route("/internal/automation", post(automations::internal))
        .with_state(state.clone());
    // The terminal WebSocket authenticates by its single-use ticket (query param), not the
    // Basic header — the desktop's tungstenite client sends no Authorization on the upgrade.
    let ws_routes = Router::new()
        .route("/api/experimental/persistent-pty/{id}/connect", get(pty::connect))
        .route("/api/vcs", get(vcs::vcs))
        .route("/api/vcs/status", get(vcs::status))
        .route("/api/vcs/diff", get(vcs::diff))
        .route("/api/vcs/branch", get(vcs::branches))
        .with_state(state.clone());
    let api = Router::new()
        .route("/api/experimental/mcp/{name}/{verb}", post(crate::api::mcp::toggle))
        .route("/api/mcp", get(crate::api::mcp::list))
        .route("/api/info", get(info))
        .route("/api/event", get(events::events))
        .route("/api/project", get(projects))
        .route("/api/location", get(location))
        .route("/api/location/reload", post(location_reload))
        .route("/api/session", get(sessions::list_sessions).post(sessions::create_session))
        .route("/api/session/active", get(active_session))
        .route("/api/session/{id}", get(sessions::get_session).patch(sessions::update_session).delete(sessions::delete_session))
        .route("/api/session/{id}/message", get(sessions::session_messages))
        .route("/api/session/{id}/view", post(sessions::mark_viewed))
        .route("/api/session/{id}/inbox", get(sessions::get_inbox))
        .route("/api/session/{id}/inbox/{item}", axum::routing::delete(sessions::cancel_inbox_item).patch(sessions::patch_inbox_item))
        .route("/api/session/{id}/permission", get(permissions::pending))
        .route("/api/session/{id}/form", get(sessions::list_forms))
        .route("/api/session/{id}/form/{form}/reply", post(sessions::reply_form))
        .route("/api/session/{id}/form/{form}", delete(sessions::cancel_form))
        .route("/api/experimental/session/{sid}/terminal", get(pty::list_terminals).post(pty::create_terminal))
        .route("/api/experimental/persistent-pty/{id}", put(pty::rename_terminal).delete(pty::remove_terminal))
        .route("/api/experimental/persistent-pty/{id}/snapshot", get(pty::snapshot))
        .route("/api/experimental/persistent-pty/{id}/connect-token", post(pty::connect_token))
        .route("/api/session/{id}/permission/{request}/reply", post(permissions::reply))
        .route("/api/session/{id}/shell", post(shells::start))
        .route("/api/shell", get(shells::list))
        .route("/api/shell/{id}", get(shells::info).delete(shells::stop))
        .route("/api/shell/{id}/output", get(shells::output))
        .route("/api/session/{id}/prompt", post(sessions::submit_prompt))
        .route("/api/session/{id}/command", post(sessions::run_command))
        .route("/api/session/{id}/model", post(sessions::switch_model))
        .route("/api/session/{id}/agent", post(sessions::switch_agent))
        .route("/api/session/{id}/interrupt", post(sessions::interrupt_session))
        .route("/api/session/{id}/compact", post(sessions::compact_session))
        .route("/api/session/{id}/revert", post(sessions::revert_now).delete(sessions::revert_clear))
        .route("/api/session/{id}/revert/stage", post(sessions::revert_stage))
        .route("/api/session/{id}/revert/commit", post(sessions::revert_commit))
        .route("/api/session/{id}/fork", post(sessions::fork_session))
        .route("/api/fs/list", get(fs::list))
        .route("/api/fs/find", get(fs::find))
        .route("/api/fs/read/{*path}", get(fs::read))
        .route("/api/experimental/automation", get(automations::list).post(automations::create))
        .route("/api/experimental/automation/{id}", get(automations::get_one).delete(automations::remove))
        .route("/api/experimental/automation/{id}/pause", post(automations::pause))
        .route("/api/experimental/automation/{id}/resume", post(automations::resume))
        .route("/api/config", get(config))
        .route("/api/model", get(models))
        .route("/api/provider", get(providers))
        .route("/api/agent", get(agents))
        .route("/api/command", get(commands))
        .fallback(not_implemented)
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth))
        .layer(axum::middleware::from_fn(move |req: axum::extract::Request, next: axum::middleware::Next| async move {
            let method = req.method().clone();
            let path = req
                .uri()
                .path_and_query()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_else(|| req.uri().path().to_owned());
            let resp = next.run(req).await;
            if log {
                eprintln!("pi-bridge: {} {} -> {}", method, path, resp.status());
            }
            resp
        }))
        .with_state(state);
    Router::new().merge(api).merge(internal).merge(ws_routes)
}

/// `ServerInfo::from_json` requires `version` (string); `pid`, `hostname`, `urls`,
/// `paths.tmp` and `capabilities.persistentPty` are optional but shape the desktop's behavior.
async fn info(State(state): State<Arc<AppState>>) -> Response {
    // One-shot degradation (armed by session delete): fails the desktop's health probe once
    // so its project-sessions cache invalidates; the very next probe succeeds again.
    if state.info_degraded_once.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "temporarily degraded (cache refresh nudge)" })),
        )
            .into_response();
    }
    Json(json!({
        "version": state.info_version(),
        "pid": std::process::id(),
        // The desktop labels the adopted (builtin) server by this field
        // (`servers/registry.rs label`), so report the backend's identity, not the machine's:
        // "pi-bridge" reads as the pi backend beside a manually-added "opencode" server,
        // where the bare machine hostname ("cachyos-x8664") read as a mystery box.
        "hostname": "pi-bridge",
        "urls": [state.base_url()],
        "paths": { "tmp": state.tmp_dir.display().to_string() },
        "capabilities": { "persistentPty": true },
    }))
    .into_response()
}

async fn projects(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!(state.projects.list().iter().map(|p| p.project_json()).collect::<Vec<_>>()))
}

/// `GET /api/location?location[directory]=…` — resolve-or-create the project for the requested
/// directory (the desktop's add-project flow calls this with the picked folder). Without a
/// directory, the startup project.
async fn location(State(state): State<Arc<AppState>>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Json<serde_json::Value> {
    let dir = q.get("location[directory]").cloned().unwrap_or_else(|| state.default_project.directory.clone());
    Json(state.projects.resolve(&dir).location_json())
}

async fn location_reload(State(state): State<Arc<AppState>>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Json<serde_json::Value> {
    let dir = q.get("location[directory]").cloned().unwrap_or_else(|| state.default_project.directory.clone());
    Json(state.projects.resolve(&dir).location_json())
}

/// No session to resume in M0; 404 reads as "none active".
async fn active_session() -> Response {
    api_error(StatusCode::NOT_FOUND, "no active session")
}

/// `/api/model` — pi's catalog in the pickers' shape (`session-view/src/pickers load_models`).
async fn models(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    match state.registry.catalog.get() {
        Some(catalog) => Json(serde_json::Value::Array(catalog.models().await)),
        None => Json(json!([])),
    }
}

/// `/api/provider` — provider order + names.
async fn providers(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    match state.registry.catalog.get() {
        Some(catalog) => Json(serde_json::Value::Array(catalog.providers().await)),
        None => Json(json!([])),
    }
}

/// `/api/command` — pi's commands (extension commands, prompt templates, skills) for the
/// composer's `/` list (`features/composer-input/src/slash.rs commands`: `[{name, description}]`).
async fn commands(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut commands = match state.registry.catalog.get() {
        Some(catalog) => catalog.commands().await,
        None => Vec::new(),
    };
    // `/automation` is bridge-side (the desktop's Automations surface checks for it with
    // `has_slash_command` before offering creation); run_command expands it to the template.
    if !commands.iter().any(|c| c.get("name").and_then(|n| n.as_str()) == Some("automation")) {
        commands.push(json!({
            "name": "automation",
            "description": "Schedule prompts or shell commands (list, pause, resume, delete too)",
        }));
    }
    Json(serde_json::Value::Array(commands))
}

/// `/api/agent` — build/plan; `load_agents` filters `mode != "subagent"`.
async fn agents() -> Json<serde_json::Value> {
    Json(json!([
        { "id": "build", "name": "Build", "mode": "build" },
        { "id": "plan", "name": "Plan", "mode": "plan" },
    ]))
}

/// `/api/config` — one document naming the configured model (its `info.model` decides the
/// desktop's default), empty when no default is pinned.
async fn config(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    match state.registry.catalog.get() {
        Some(catalog) => Json(serde_json::Value::Array(catalog.config_documents().await)),
        None => Json(json!([])),
    }
}

/// Every `/api/*` route we have not implemented answers 404: exactly the status set the
/// desktop treats as "this server does not expose it" (404 | 405 | 501).
async fn not_implemented() -> Response {
    api_error(StatusCode::NOT_FOUND, "not implemented by pi-bridge (M0)")
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
