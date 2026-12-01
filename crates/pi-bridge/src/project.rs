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

/// All projects the bridge knows, keyed by canonical directory. The desktop adds projects via
/// `GET /api/location?location[directory]=…` (resolve-or-create), so the bridge must resolve
/// ANY directory, not just the one it started with.
#[derive(Clone, Default)]
pub struct ProjectRegistry {
    by_dir: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, ProjectInfo>>>,
}

impl ProjectRegistry {
    /// Resolves `dir` to a project, creating it on first sight. Canonicalizes so symlinks and
    /// `.`/`..` don't make duplicates.
    pub fn resolve(&self, dir: &str) -> ProjectInfo {
        let canonical = std::fs::canonicalize(dir)
            .map(|p| {
                let s = p.display().to_string();
                // Windows canonicalize yields a \\?\ verbatim prefix; strip it so paths
                // compare equal to the desktop's.
                s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
            })
            .unwrap_or_else(|_| dir.to_owned());
        if let Ok(map) = self.by_dir.lock()
            && let Some(p) = map.get(&canonical)
        {
            return p.clone();
        }
        let info = ProjectInfo::detect(std::path::Path::new(&canonical));
        if let Ok(mut map) = self.by_dir.lock() {
            map.insert(canonical, info.clone());
        }
        info
    }

    pub fn list(&self) -> Vec<ProjectInfo> {
        let Ok(map) = self.by_dir.lock() else { return Vec::new() };
        let mut out: Vec<ProjectInfo> = map.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    #[allow(dead_code)] // for session→project lookups as multi-project grows
    pub fn get_by_id(&self, id: &str) -> Option<ProjectInfo> {
        self.by_dir.lock().ok()?.values().find(|p| p.id == id).cloned()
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
