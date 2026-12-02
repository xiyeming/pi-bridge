//! `GET /api/fs/{list,find,read}` — the desktop's file pickers, mentions, and preview reads.
//!
//! Shapes (`crates/opencode-kit/src/servers/fs.rs`):
//! - `list`/`find` → `{ location: {directory}, data: [{path, type: "file"|"directory"}] }`
//!   (paths may be absolute; the client joins relative ones onto `location`);
//! - `read/{encoded-path}?location[directory]=…` → the raw bytes.
//!
//! Every path is canonicalized and required to stay under the project root.

use std::path::PathBuf;
use std::path::Path as FsPath;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::state::AppState;

#[derive(serde::Deserialize)]
pub struct FsQuery {
    #[serde(rename = "location[directory]")]
    location: Option<String>,
    #[serde(rename = "path")]
    path: Option<String>,
    #[serde(rename = "query")]
    query: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "limit")]
    limit: Option<u32>,
}

/// Canonicalized project root every fs path must stay under.
/// The confinement root for a request: the project containing the requested location, else the
/// location itself (multi-project: each project's fs is confined to its own root).
fn root_for(state: &AppState, location: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(location)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| location.to_owned());
    // The project whose directory contains (or equals) the location. The separator is the
    // platform's (`/` unix, `\` windows); canonical paths use it already.
    let sep = std::path::MAIN_SEPARATOR;
    if let Some(project) = state
        .projects
        .list()
        .into_iter()
        .filter(|p| canonical == p.directory || canonical.starts_with(&format!("{}{sep}", p.directory)))
        .max_by_key(|p| p.directory.len())
    {
        return PathBuf::from(project.directory);
    }
    PathBuf::from(canonical)
}

fn confine(root_dir: &FsPath, requested: &str) -> Option<PathBuf> {
    let root_canonical = root_dir.canonicalize().ok()?;
    let candidate = if FsPath::new(requested).is_absolute() {
        PathBuf::from(requested)
    } else {
        root_dir.join(requested)
    };
    // How many leading components belong to the root; a candidate outside the root is
    // rejected outright, everything else is normalized lexically (no filesystem state
    // involved, so ".." can never sneak past by way of symlinks or missing files).
    let root_components: usize = root_canonical.components().count();
    if !candidate.starts_with(&root_canonical) {
        return None;
    }
    let mut stack: Vec<std::ffi::OsString> =
        root_canonical.components().map(|c| c.as_os_str().to_owned()).collect();
    for component in candidate.components().skip(root_components) {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                stack.pop();
            }
            std::path::Component::Normal(name) => stack.push(name.to_owned()),
            _ => {}
        }
    }
    let resolved: PathBuf = stack.iter().collect();
    resolved.starts_with(&root_canonical).then_some(resolved)
}

fn entry_json(path: &FsPath, root_dir: &FsPath, is_dir: bool) -> serde_json::Value {
    let absolute = path.display().to_string();
    let relative = path.strip_prefix(root_dir).map(|p| p.display().to_string()).unwrap_or_else(|_| absolute.clone());
    json!({
        "path": relative,
        "absolute": absolute,
        "type": if is_dir { "directory" } else { "file" },
    })
}

/// `GET /api/fs/list?location[directory]=…&path=…`
pub async fn list(State(state): State<Arc<AppState>>, Query(q): Query<FsQuery>) -> Response {
    // The desktop lists `path` RELATIVE TO `location` (`client.file.list`): both are sent
    // (location = the project root, path = the folder being expanded). Using location alone
    // returned the root's entries for every folder, so expanded folders showed nothing.
    let location = q.location.as_deref().unwrap_or(&state.default_project.directory);
    let root_dir = root_for(&state, location);
    let Some(location_dir) = confine(&root_dir, location) else {
        return api_error(StatusCode::FORBIDDEN, "path escapes the project root");
    };
    let dir = match q.path.as_deref().filter(|p| !p.is_empty()) {
        Some(path) => location_dir.join(path),
        None => location_dir.clone(),
    };
    let Some(dir) = confine(&root_dir, &dir.display().to_string()) else {
        return api_error(StatusCode::FORBIDDEN, "path escapes the project root");
    };
    let mut data = Vec::new();
    if let Ok(read) = std::fs::read_dir(&dir) {
        let mut rows: Vec<_> = read.flatten().collect();
        rows.sort_by_key(|e| (e.file_type().map(|t| t.is_file()).unwrap_or(true), e.file_name()));
        for entry in rows {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            // Entries' paths are relative to `location` (the desktop joins them back onto it).
            data.push(entry_json(&entry.path(), &location_dir, is_dir));
        }
    }
    Json(json!({ "location": { "directory": location_dir.display().to_string() }, "data": data })).into_response()
}

/// `GET /api/fs/find?location[directory]=…&query=…&type=…&limit=…` — a bounded walk with
/// substring (case-insensitive) name matching, skipping noise directories.
pub async fn find(State(state): State<Arc<AppState>>, Query(q): Query<FsQuery>) -> Response {
    let location = q.location.as_deref().unwrap_or(&state.default_project.directory);
    let root_dir = root_for(&state, location);
    let Some(dir) = confine(&root_dir, location) else {
        return api_error(StatusCode::FORBIDDEN, "path escapes the project root");
    };
    let needle = q.query.clone().unwrap_or_default().to_lowercase();
    let want_kind = q.kind.as_deref();
    // The desktop's link resolver asks for 200 (`code_paths.rs` fetch_live_find(_, _, _, 200));
    // clamping below that silently halved its candidate pool.
    let limit = q.limit.unwrap_or(10).clamp(1, 500) as usize;
    let mut data = Vec::new();
    let mut budget = WalkBudget { visited: 0, deadline: std::time::Instant::now() + WALK_TIME_BUDGET };
    walk(&dir, &root_dir, &needle, want_kind, limit, &mut data, 0, &mut budget);
    Json(json!({ "location": { "directory": dir.display().to_string() }, "data": data })).into_response()
}

const SKIP_DIRS: [&str; 7] = [".git", "node_modules", "target", "dist", "build", ".venv", "__pycache__"];
/// Deep monorepo paths are real (`apps/desktop/src/session/timeline/agent_rows/…` is 7 below
/// the project root); the old hard 6 hid them from the desktop's link resolver, which then
/// fell back to "open the tree". Budget the walk instead of amputating it.
const MAX_DEPTH: usize = 16;
const MAX_VISITED: usize = 50_000;
const WALK_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

struct WalkBudget {
    visited: usize,
    deadline: std::time::Instant,
}

impl WalkBudget {
    fn exhausted(&self) -> bool {
        self.visited >= MAX_VISITED || std::time::Instant::now() >= self.deadline
    }
}

#[allow(clippy::too_many_arguments)] // the walk's context rides along recursion; a struct would just rename the params
fn walk(dir: &FsPath, root_dir: &FsPath, needle: &str, kind: Option<&str>, limit: usize, out: &mut Vec<serde_json::Value>, depth: usize, budget: &mut WalkBudget) {
    if out.len() >= limit || depth > MAX_DEPTH || budget.exhausted() {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut rows: Vec<_> = read.flatten().collect();
    rows.sort_by_key(|e| e.file_name());
    // A query with a separator names a path tail (`agent_rows/mod.rs`): match it against the
    // workspace-relative path, not the file name (no file name contains `/`).
    let path_query = needle.contains('/');
    for entry in rows {
        if out.len() >= limit || budget.exhausted() {
            return;
        }
        budget.visited += 1;
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            walk(&entry.path(), root_dir, needle, kind, limit, out, depth + 1, budget);
            continue;
        }
        if !needle.is_empty() {
            if path_query {
                let relative = entry
                    .path()
                    .strip_prefix(root_dir)
                    .map(|p| p.display().to_string().replace('\\', "/").to_lowercase())
                    .unwrap_or_default();
                if !relative.contains(needle) {
                    continue;
                }
            } else if !name.to_lowercase().contains(needle) {
                continue;
            }
        }
        if let Some(want) = kind
            && want != "file"
        {
            continue;
        }
        out.push(entry_json(&entry.path(), root_dir, false));
    }
}

/// `GET /api/fs/read/{encoded-path}?location[directory]=…` — the raw bytes.
pub async fn read(State(state): State<Arc<AppState>>, Path(encoded): Path<String>, Query(q): Query<FsQuery>) -> Response {
    let location = q.location.as_deref().unwrap_or(&state.default_project.directory);
    let root_dir = root_for(&state, location);
    // The desktop sends `path` RELATIVE TO `location[directory]` (the session's directory,
    // `features/files/src/data.rs`), not to the default project: join it onto `location`,
    // exactly like `list` does, or previews 404 whenever the session dir isn't the default.
    let Some(base) = confine(&root_dir, location) else {
        return api_error(StatusCode::FORBIDDEN, "path escapes the project root");
    };
    let decoded = percent_decode(&encoded);
    let requested = if FsPath::new(&decoded).is_absolute() {
        decoded
    } else {
        base.join(&decoded).display().to_string()
    };
    let Some(path) = confine(&root_dir, &requested) else {
        return api_error(StatusCode::FORBIDDEN, "path escapes the project root");
    };
    if path.is_dir() {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "is a directory");
    }
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mime = mime_of(&path);
            ([(axum::http::header::CONTENT_TYPE, mime)], bytes).into_response()
        }
        Err(e) => api_error(StatusCode::NOT_FOUND, &format!("read {}: {e}", path.display())),
    }
}

fn mime_of(path: &FsPath) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        // OpenCode serves HTML files as text/plain: the client's bytes() rejects text/html
        // outright (it's the captive-portal tell — `http.rs` bytes()).
        "html" | "htm" => "text/plain; charset=utf-8",
        "md" | "rs" | "py" | "ts" | "tsx" | "js_txt" | "toml" | "yaml" | "yml" | "sh" | "txt" | "log" | "xml" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 && i + 2 <= bytes.len() - 1 + 1 {
            let hex = bytes.get(i + 1..i + 3);
            if let Some(hex) = hex
                && let Ok(byte) = u8::from_str_radix(&String::from_utf8_lossy(hex), 16)
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod find_walk_tests {
    //! The desktop's file-link resolver lives or dies by find's reach (`code_paths.rs`):
    //! deep files must be found (the old depth-6 cap sent their clicks to the bare tree),
    //! and a query with `/` names a path tail.
    use super::*;

    fn seed_tree() -> PathBuf {
        let root = std::env::temp_dir().join(format!("pi-bridge-find-{}", uuid::Uuid::new_v4().simple()));
        // A file 8 directories below the root — past the old depth-6 cap.
        let deep = root.join("a/b/c/d/e/f/g/h");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("deep_target.rs"), "x").unwrap();
        std::fs::create_dir_all(root.join("src/agent_rows")).unwrap();
        std::fs::write(root.join("src/agent_rows/mod.rs"), "x").unwrap();
        std::fs::write(root.join("src/lib.rs"), "x").unwrap();
        // Skipped noise stays skipped.
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/deep_target.rs"), "x").unwrap();
        root
    }

    fn find(root: &FsPath, needle: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut budget = WalkBudget { visited: 0, deadline: std::time::Instant::now() + WALK_TIME_BUDGET };
        walk(root, root, needle, Some("file"), 200, &mut out, 0, &mut budget);
        out.iter().filter_map(|v| v["path"].as_str().map(str::to_owned)).collect()
    }

    #[test]
    fn finds_files_past_the_old_depth_cap() {
        let root = seed_tree();
        let hits = find(&root, "deep_target.rs");
        assert_eq!(hits, vec!["a/b/c/d/e/f/g/h/deep_target.rs".to_string()]);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn path_query_matches_the_relative_tail() {
        let root = seed_tree();
        assert_eq!(find(&root, "agent_rows/mod.rs"), vec!["src/agent_rows/mod.rs".to_string()]);
        assert!(find(&root, "nowhere/mod.rs").is_empty());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn skip_dirs_stay_skipped() {
        let root = seed_tree();
        assert!(find(&root, "deep_target.rs").iter().all(|p| !p.starts_with("target/")));
        std::fs::remove_dir_all(root).ok();
    }
}
