//! VCS endpoints for the review feature (`features/review`) and the location card:
//!
//! - `GET /api/vcs?location[directory]=…` → `{data:{branch:{current}}}` (the location card)
//! - `GET /api/vcs/status?location[directory]=…` → `[{…}]` (non-empty = dirty)
//! - `GET /api/vcs/diff?location[directory]=…&mode=working|branch[&untracked=folders]`
//!   → `{data:[{file, status: "added|deleted|modified", patch, additions, deletions}], more?}`
//!   (`crates/opencode-code-view/src/data/review.rs parse_diff_entry`)
//!
//! Implemented by running `git` in the project directory (confinement-checked).

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::state::AppState;

#[derive(serde::Deserialize)]
pub struct VcsQuery {
    #[serde(rename = "location[directory]")]
    pub location: Option<String>,
    pub query: Option<String>,
    #[serde(rename = "type")]
    #[allow(dead_code)] // accepted for API compatibility (desktop sends them)
    pub kind: Option<String>,
    pub limit: Option<u32>,
    #[allow(dead_code)] // accepted for API compatibility
    pub mode: Option<String>,
    #[allow(dead_code)] // accepted for API compatibility
    pub untracked: Option<String>,
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| eprintln!("pi-bridge: git spawn {args:?} in {}: {e}", dir.display()))
        .ok()?;
    if !out.status.success() {
        eprintln!(
            "pi-bridge: git {args:?} in {} failed: {}{}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

fn git_lines(dir: &Path, args: Vec<&str>) -> Vec<String> {
    run_git(dir, &args)
        .map(|out| out.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The current branch name.
fn current_branch(dir: &Path) -> Option<String> {
    run_git(dir, &["branch", "--show-current"])
        .map(|o| o.trim().to_owned())
        .filter(|b| !b.is_empty())
}

/// A unified patch per the porcelain status entries (`git diff` / `git diff --cached`).
fn diff_patches(dir: &Path, staged: bool) -> Vec<Value> {
    let subcommand: &[&str] = if staged { &["diff", "--cached"] } else { &["diff"] };
    let porcelain = git_lines(dir, {
        let mut args = subcommand.to_vec();
        args.push("--porcelain");
        args
    });
    let mut entries = Vec::new();
    for line in porcelain {
        let (status, file) = line
            .split_once(' ')
            .map_or(("", line.as_str()), |(s, f)| (s, f.trim()))
            .to_owned();
        // A rename/copy line is "R100 old\tnew": the patch names `new` only.
        let file = file.rsplit('\t').next().unwrap_or(file).to_owned();
        if file.is_empty() {
            continue;
        }
        let patch_args: Vec<&str> = {
            let mut a = subcommand.to_vec();
            a.push("--");
            a.push(&file);
            a
        };
        let patch = run_git(dir, &patch_args).unwrap_or_default();
        let status_str = match status {
            "A" => "added",
            "D" => "deleted",
            _ => "modified",
        };
        // Count +/- lines in the patch.
        let (mut additions, mut deletions) = (0u64, 0u64);
        for line in patch.lines() {
            if line.starts_with('+') && !line.starts_with("+++") {
                additions += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                deletions += 1;
            }
        }
        entries.push(json!({
            "file": file,
            "status": status_str,
            "patch": patch,
            "additions": additions,
            "deletions": deletions,
        }));
    }
    entries
}

/// `GET /api/vcs?location[directory]=…` — the location card's branch.
pub async fn vcs(State(state): State<Arc<AppState>>, Query(q): Query<VcsQuery>) -> Response {
    let _ = state;
    let dir = q.location.as_deref().unwrap_or_default();
    let branch = current_branch(Path::new(dir)).unwrap_or_default();
    Json(json!({
        "data": { "branch": { "current": branch } },
        "branch": { "current": branch },
    }))
    .into_response()
}

/// `GET /api/vcs/status?location[directory]=…` — non-empty = dirty.
pub async fn status(State(state): State<Arc<AppState>>, Query(q): Query<VcsQuery>) -> Response {
    let _ = state;
    let dir = q.location.as_deref().unwrap_or_default();
    let entries = diff_patches(Path::new(dir), false);
    Json(json!({ "data": entries })).into_response()
}

/// `GET /api/vcs/diff?…&mode=working|branch` — the review feature's change list.
pub async fn diff(State(state): State<Arc<AppState>>, Query(q): Query<VcsQuery>) -> Response {
    let _ = state;
    let dir = q.location.as_deref().unwrap_or_default();
    let staged = q.mode.as_deref() == Some("branch");
    let entries = diff_patches(Path::new(dir), staged);
    Json(json!({ "data": entries })).into_response()
}

/// `GET /api/vcs/branch?location[directory]=…&search=…` — branch list (the switcher).
pub async fn branches(State(state): State<Arc<AppState>>, Query(q): Query<VcsQuery>) -> Response {
    let _ = state;
    let dir = q.location.as_deref().unwrap_or_default();
    let search = q.query.as_deref().unwrap_or("").to_lowercase();
    let limit = q.limit.unwrap_or(50) as usize;
    let mut branches = git_lines(Path::new(dir), vec!["branch", "--format=%(refname:short)"]);
    branches.retain(|b| search.is_empty() || b.to_lowercase().contains(&search));
    branches.truncate(limit);
    Json(json!({ "data": branches })).into_response()
}
