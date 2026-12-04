//! MCP server management (`GET /api/mcp` + `POST /api/experimental/mcp/{name}/{verb}`): the
//! desktop's MCP settings/connect UI reads a server list with connection status and toggles
//! servers (`client.rs` `mcp_servers` / `mcp_toggle`, verb `connect` | `disconnect`).
//!
//! pi's side of the contract is `~/.pi/agent/mcp.json` (user level) and `<project>/.pi/mcp.json`
//! (project level; `pi docs/mcp.md`). A project entry without `command`/`url` overrides only
//! `enabled`/`exposure`/`toolExposure` of the user-level server — the same rule the merge below
//! implements. pi has no RPC for MCP state, so the bridge reads/writes those files directly:
//! status is derived from `enabled` (a server pi failed to connect still reports "connected";
//! the real fix is an MCP status RPC in pi). A toggle re-reads only on the next child spawn,
//! so idle children are recycled after a successful toggle.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::state::AppState;

/// User-level pi MCP config: `~/.pi/agent/mcp.json` (`docs/mcp.md#configure-servers`).
fn user_mcp_file() -> PathBuf {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    PathBuf::from(home)
        .join(".pi")
        .join("agent")
        .join("mcp.json")
}

/// Reads a `{"mcpServers": {…}}` file; missing file → empty map.
fn read_servers(path: &std::path::Path) -> BTreeMap<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        eprintln!("pi-bridge: {} unreadable; ignoring", path.display());
        return BTreeMap::new();
    };
    v.get("mcpServers")
        .and_then(|m| m.as_object())
        .map(|obj| obj.iter().map(|(k, val)| (k.clone(), val.clone())).collect())
        .unwrap_or_default()
}

/// Writes the map back wrapped in `{"mcpServers": …}` (pretty, trailing newline).
fn write_servers(path: &std::path::Path, servers: &BTreeMap<String, Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let doc = json!({ "mcpServers": servers });
    std::fs::write(path, serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n")
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// The effective view for one directory: user servers overridden per-entry by the project file.
fn effective_servers(directory: &str) -> Vec<(String, bool, bool)> {
    // (name, enabled, project_only)
    let user = read_servers(&user_mcp_file());
    let project_file = std::path::Path::new(directory).join(".pi").join("mcp.json");
    let project = read_servers(&project_file);
    merge_servers(user, project)
}

/// pi's override rule (`docs/mcp.md#configure-servers`): a project entry replaces only
/// `enabled`/`exposure`/`toolExposure` of the user-level server; project-only names append.
fn merge_servers(
    user: BTreeMap<String, Value>,
    project: BTreeMap<String, Value>,
) -> Vec<(String, bool, bool)> {
    let enabled_of = |entry: Option<&Value>| {
        entry.and_then(|e| e.get("enabled")).and_then(|e| e.as_bool()).unwrap_or(true)
    };
    let mut names: Vec<String> = user.keys().cloned().collect();
    for name in project.keys() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let in_user = user.contains_key(&name);
            let in_project = project.contains_key(&name);
            let enabled = if in_project {
                enabled_of(project.get(&name))
            } else {
                enabled_of(user.get(&name))
            };
            (name, enabled, in_project && !in_user)
        })
        .collect()
}

/// `GET /api/mcp?location[directory]=…` — the desktop's server list. Status is derived from
/// the effective `enabled` flag: "connected" or "disabled" (pi keeps no queryable connection
/// state; see the module comment).
pub async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = query
        .get("location[directory]")
        .cloned()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| state.default_project.directory.clone());
    let servers: Vec<Value> = effective_servers(&directory)
        .into_iter()
        .map(|(name, enabled, _)| {
            json!({
                "name": name,
                "status": { "status": if enabled { "connected" } else { "disabled" } },
            })
        })
        .collect();
    (StatusCode::OK, Json(Value::Array(servers))).into_response()
}

/// Recycles idle children so the next use respawns with the new `mcp.json`; running turns are
/// left alone (their servers were resolved at spawn).
fn recycle_idle_children(state: &Arc<AppState>) {
    for meta in state.registry.list() {
        if let Some(session) = state.registry.session(&meta.id)
            && !session.is_running()
            && session.pi().is_some()
        {
            session.shutdown();
        }
    }
}

/// `POST /api/experimental/mcp/{name}/{connect|disconnect}?location[directory]=…` — sets
/// `enabled` on the entry where the server is defined (project file wins over user file; an
/// unknown name creates nothing). Answers 200 like opencode, 404 for an unknown server.
pub async fn toggle(
    State(state): State<Arc<AppState>>,
    Path((name, verb)): Path<(String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if verb != "connect" && verb != "disconnect" {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown verb" }))).into_response();
    }
    let enabled = verb == "connect";
    let directory = query
        .get("location[directory]")
        .cloned()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| state.default_project.directory.clone());

    let project_file = std::path::Path::new(&directory).join(".pi").join("mcp.json");
    let user_file = user_mcp_file();

    // Pick the file to edit: the project entry if present (override or project-only), else the
    // user entry; an unknown name is only created in the user file.
    let (target, mut servers) = if read_servers(&project_file).contains_key(&name) {
        (project_file.clone(), read_servers(&project_file))
    } else {
        (user_file.clone(), read_servers(&user_file))
    };
    let Some(entry) = servers.get_mut(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no such MCP server: {name}") })),
        )
            .into_response();
    };
    if !entry.is_object() {
        // A non-object entry (never valid) is replaced by a bare enabled override.
        *entry = json!({});
    }
    entry["enabled"] = json!(enabled);
    if let Err(e) = write_servers(&target, &servers) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
    }
    recycle_idle_children(&state);
    eprintln!("pi-bridge: mcp {} {} -> {}", name, if enabled { "enabled" } else { "disabled" }, target.display());
    (StatusCode::OK, Json(json!({}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_user_project_override_and_project_only_entries() {
        let user = BTreeMap::from([
            ("docs".to_owned(), json!({ "url": "https://x", "enabled": true })),
            ("fs".to_owned(), json!({ "command": "npx" })),
        ]);
        let project = BTreeMap::from([
            // override-only entry (no command/url): flips the user server off
            ("fs".to_owned(), json!({ "enabled": false })),
            // project-only server
            ("internal".to_owned(), json!({ "command": "./serve.sh" })),
        ]);
        let merged = merge_servers(user, project);
        assert_eq!(
            merged,
            vec![
                ("docs".to_owned(), true, false),
                ("fs".to_owned(), false, false),
                ("internal".to_owned(), true, true),
            ]
        );
    }

    #[test]
    fn servers_roundtrip_keeps_unknown_fields() {
        let dir = std::env::temp_dir().join(format!("pi-bridge-mcp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("mcp.json");
        let mut servers = read_servers(&path);
        assert!(servers.is_empty());
        servers.insert(
            "docs".to_owned(),
            json!({ "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ${T}" } }),
        );
        write_servers(&path, &servers).unwrap();
        let back = read_servers(&path);
        assert_eq!(back["docs"]["url"], "https://example.com/mcp");
        assert_eq!(back["docs"]["headers"]["Authorization"], "Bearer ${T}");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
