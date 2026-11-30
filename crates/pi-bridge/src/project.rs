//! The one project M0 exposes. Its JSON shape is what opencode-kit's
//! `project::parse_project` reads (`id`, `worktree`/`canonical`, `vcs`, `name`,
//! `sandboxes`, `time.active`, `icon`) — fields it tolerates being absent are omitted.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::now_secs;

#[derive(Clone, Debug)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub directory: String,
    pub canonical: String,
    /// `"git"` when the directory holds a `.git`, absent otherwise.
    pub vcs: Option<String>,
}

impl ProjectInfo {
    pub fn detect(dir: &Path) -> Self {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let directory = canonical.display().to_string();
        let vcs = canonical.join(".git").exists().then(|| "git".to_string());
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| directory.clone());
        ProjectInfo {
            id: project_id(&directory),
            name,
            directory: directory.clone(),
            canonical: directory,
            vcs,
        }
    }

    /// `/api/project`'s element shape.
    pub fn project_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "worktree": self.directory,
            "canonical": self.canonical,
            "name": self.name,
            "vcs": self.vcs,
            "time": { "active": now_secs() },
        })
    }

    /// `/api/location`'s shape (`LocationInfo` reads `directory` + `project{id,directory,canonical}`).
    pub fn location_json(&self) -> serde_json::Value {
        serde_json::json!({
            "directory": self.directory,
            "project": {
                "id": self.id,
                "directory": self.directory,
                "canonical": self.canonical,
            }
        })
    }
}

/// A stable id for a directory without pulling a hash crate: SipHash via `DefaultHasher`.
/// Stability is per-process-family (std does not promise a fixed key across releases);
/// good enough for M0 — the desktop keys projects by this id within one run.
fn project_id(directory: &str) -> String {
    static SALT: AtomicU64 = AtomicU64::new(0);
    let salt = SALT.load(Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    directory.hash(&mut hasher);
    salt.hash(&mut hasher);
    let h = hasher.finish();
    let _ = SALT.compare_exchange(0, h, Ordering::Relaxed, Ordering::Relaxed);
    format!("proj-{h:016x}")
}
