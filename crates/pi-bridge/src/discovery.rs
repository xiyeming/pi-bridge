//! `service.json` registration: how the desktop finds a local OpenCode(-compatible) server.
//!
//! opencode-kit discovers (first match wins):
//! 1. `$OPENCODE_CONFIG_DIR/service.json`
//! 2. `<XDG_STATE_HOME>/opencode/service.json` (else `~/.local/state/…`) — the registration
//!    `opencode serve --service` writes: `{"id","version","url","pid","password"}`
//! 3. `~/.config/opencode/service.json` — the CLI config: `{"hostname","port","password"}`
//!
//! We write the state-dir registration. If a file is already there we keep a backup and put
//! it back on graceful shutdown. If it belongs to a *live* server we refuse to take over.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::state::AppState;

/// What one registration left behind, so shutdown can undo it.
pub struct RegistrationGuard {
    path: PathBuf,
    backup: Option<PathBuf>,
    ours: bool,
}

impl RegistrationGuard {
    /// Put the previous registration back (or remove ours when there was none).
    pub fn restore(self) {
        match self.backup {
            Some(bak) => {
                let _ = std::fs::rename(&bak, &self.path);
            }
            None if self.ours => {
                let _ = std::fs::remove_file(&self.path);
            }
            None => {}
        }
    }
}

pub fn registration_path(state: &AppState) -> PathBuf {
    if let Some(dir) = &state.config.state_dir {
        return dir.join("opencode").join("service.json");
    }
    // XDG_STATE_HOME, else ~/.local/state
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir().join(".local").join("state"),
    };
    base.join("opencode").join("service.json")
}

pub fn registration_path_display(state: &AppState) -> String {
    registration_path(state).display().to_string()
}

/// Write the registration, backing up whatever was there.
pub fn register(state: &AppState) -> Result<RegistrationGuard, String> {
    let path = registration_path(state);
    let dir = path
        .parent()
        .ok_or_else(|| "registration path has no parent".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    if let Some(pid) = existing_live_server(&path) {
        return Err(format!(
            "a live OpenCode server (pid {pid}) owns {}; stop it first, or run with --no-register",
            path.display()
        ));
    }

    let backup_path = if path.exists() {
        let bak = path.with_extension("json.pi-bridge-bak");
        std::fs::copy(&path, &bak).map_err(|e| format!("cannot back up {}: {e}", path.display()))?;
        Some(bak)
    } else {
        None
    };

    let record = json!({
        "id": uuid::Uuid::new_v4(),
        "version": format!("pi-bridge-{}", state.version),
        "url": state.base_url(),
        "pid": std::process::id(),
        "password": state.password,
    });
    let body = serde_json::to_string(&record).map_err(|e| format!("serialize service.json: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;

    Ok(RegistrationGuard { path, backup: backup_path, ours: true })
}

/// When the existing registration names a process that is still running, return its pid.
fn existing_live_server(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = v.get("pid")?.as_u64()?;
    if pid == std::process::id() as u64 || pid == 0 {
        return None;
    }
    process_alive(pid).then(|| pid.to_string())
}

/// Best-effort liveness: signal 0 on unix.
fn process_alive(pid: u64) -> bool {
    #[cfg(unix)]
    {
        // kill(2) with signal 0 only probes existence/permission; std does not expose it,
        // so declare the one symbol we need.
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: probe-only syscall with valid arguments.
        unsafe { kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// `$HOME` (or a graceful fallback; discovery simply fails later if it does not exist).
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}
