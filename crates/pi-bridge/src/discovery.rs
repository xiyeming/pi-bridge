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
        "version": state.info_version(),
        "url": state.base_url(),
        "pid": std::process::id(),
        "password": state.password,
    });
    let body = serde_json::to_string(&record).map_err(|e| format!("serialize service.json: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;

    Ok(RegistrationGuard { path, backup: backup_path, ours: true })
}

/// Re-asserts the registration every few seconds while the bridge runs: the desktop spawns its
/// own `opencode serve` the moment a probe fails (bridge restarts, say), and that server
/// overwrites `service.json` — after which the desktop flip-flops between the two servers and
/// refetches everything on each flip. While WE are alive, the registration is ours.
pub fn keep_registered(state: &AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let expected_url = state.base_url();
    let path = registration_path(state);
    let version = state.version.to_owned();
    let password = state.password.clone();
    let pid = std::process::id();
    tokio::spawn(async move {
        let state_owned = RegisteredIdentity { url: expected_url.clone(), version, password, pid };
        let expected_url = expected_url.clone();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {},
                _ = stop.changed() => return,
            }
            let ours = std::fs::read_to_string(&path)
                .ok()
                .and_then(|current| serde_json::from_str::<serde_json::Value>(&current).ok())
                .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(|u| u == expected_url))
                .unwrap_or(false);
            if !ours {
                let _ = std::fs::write(&path, registration_body(&state_owned));
                eprintln!(
                    "pi-bridge: re-asserted registration (another server had claimed {})",
                    path.display()
                );
            }
        }
    });
}

fn registration_body(state: &RegisteredIdentity) -> String {
    serde_json::json!({
        "id": uuid::Uuid::new_v4(),
        "version": format!("pi-bridge-{}", state.version),
        "url": state.url,
        "pid": state.pid,
        "password": state.password,
    })
    .to_string()
}

/// The identity `keep_registered` re-writes, owned so it can live in the spawned task.
struct RegisteredIdentity {
    url: String,
    version: String,
    password: String,
    pid: u32,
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

/// Best-effort liveness: signal 0 on unix, and a zombie (`kill -9` before its parent reaps)
/// counts as dead — otherwise a freshly killed competitor blocks re-registration.
fn process_alive(pid: u64) -> bool {
    #[cfg(unix)]
    {
        // kill(2) with signal 0 only probes existence/permission; std does not expose it,
        // so declare the one symbol we need.
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: probe-only syscall with valid arguments.
        if unsafe { kill(pid as i32, 0) } != 0 {
            return false;
        }
        // A zombie still answers kill(0); read its state from /proc.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // state is the field after the closing paren of the comm (which may contain spaces).
            if let Some(after) = stat.rsplit(')').next()
                && after.trim_start().starts_with('Z') {
                    return false;
                }
        }
        true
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
