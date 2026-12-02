//! Interactive shells — the desktop's `!command` (`POST /api/session/{id}/shell`).
//!
//! Runs pi's native `bash` RPC on the session's child (`rpc-commands.md`: output lands in the
//! session as a `BashExecutionMessage`, so the next prompt's context includes it unless
//! excluded — matching opencode, where `!cmd` output joins the context). While it runs the
//! shell is listed for the desktop's running-work capsule (`shell.created`/`shell.exited`
//! events + `GET /api/shell*`, shapes from `features/subagents/src/shells/{mod,tail}.rs`);
//! when it ends the transcript gains a `type:"shell"` message (`model/parse.rs:151`) and a
//! `session.synthetic` finished-notice shows the result in the live timeline
//! (`model/notice.rs:117`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShellStatus {
    Running,
    Exited,
    Timeout,
}

pub struct ShellEntry {
    pub id: String,
    pub session: String,
    pub directory: String,
    pub command: String,
    pub started_ms: i64,
    pub status: ShellStatus,
    pub exit: Option<i64>,
    pub output: String,
    pub truncated: bool,
}

impl ShellEntry {
    /// `ShellInfo` (`shells/mod.rs parse`): the capsule lists `status == "running"` only.
    pub fn info_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "command": self.command,
            "status": match self.status {
                ShellStatus::Running => "running",
                ShellStatus::Exited => "exited",
                ShellStatus::Timeout => "timeout",
            },
            "metadata": { "sessionID": self.session },
            "time": { "started": self.started_ms },
        })
    }
}

/// Every shell the bridge knows, running or finished (finished ones stay for output reads and
/// the transcript; the desktop filters by status).
#[derive(Default, Clone)]
pub struct ShellHub {
    shells: Arc<Mutex<HashMap<String, Arc<Mutex<ShellEntry>>>>>,
}

impl ShellHub {
    pub fn insert(&self, entry: ShellEntry) -> Arc<Mutex<ShellEntry>> {
        let entry = Arc::new(Mutex::new(entry));
        if let Ok(mut shells) = self.shells.lock() {
            shells.insert(entry.lock().map(|e| e.id.clone()).unwrap_or_default(), entry.clone());
        }
        entry
    }

    pub fn get(&self, id: &str) -> Option<Arc<Mutex<ShellEntry>>> {
        self.shells.lock().ok()?.get(id).cloned()
    }

    /// Shells of one directory (the capsule's `GET /api/shell?location[directory]=…`).
    pub fn list(&self, directory: &str) -> Vec<serde_json::Value> {
        let Ok(shells) = self.shells.lock() else { return Vec::new() };
        let mut out: Vec<_> = shells
            .values()
            .filter_map(|s| s.lock().ok())
            .filter(|e| e.directory == directory)
            .map(|e| (e.started_ms, e.info_json()))
            .collect();
        out.sort_by_key(|(started, _)| *started);
        out.into_iter().map(|(_, j)| j).collect()
    }
}
