//! pi-bridge: an OpenCode-Server-API compatible front for the [pi](https://github.com/badlogic/pi-mono)
//! coding agent.
//!
//! M0 ("connection surface"): the desktop discovers us through the same `service.json`
//! registration `opencode serve --service` writes, answers `GET /api/info`, keeps
//! `GET /api/event` (SSE) alive with a `server.connected` handshake and heartbeats, and
//! stubs the startup reads (`/api/project`, `/api/location`, `/api/session`) with empty
//! shapes. Anything unimplemented answers 404/501, which opencode-kit reads as "endpoint
//! unsupported" and degrades gracefully.
//!
//! Diagnostics go to stderr; stdout is reserved for the one machine-readable
//! `PI-BRIDGE-READY {json}` line so scripts and CI can pick up the URL and password.

mod api;
mod auth;
mod discovery;
mod hub;
mod project;
mod state;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use state::{AppState, BridgeConfig};

fn main() -> ExitCode {
    let cfg = match BridgeConfig::from_args(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("pi-bridge: {msg}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("pi-bridge: failed to start async runtime: {e}");
            return ExitCode::from(1);
        }
    };
    runtime.block_on(run(cfg))
}

async fn run(cfg: BridgeConfig) -> ExitCode {
    let listener = match tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], cfg.port))).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("pi-bridge: cannot bind 127.0.0.1:{}: {e}", cfg.port);
            return ExitCode::from(1);
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);

    let tmp_dir = std::env::temp_dir().join(format!("pi-bridge-{port}"));
    if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
        eprintln!("pi-bridge: cannot create tmp dir {}: {e}", tmp_dir.display());
        return ExitCode::from(1);
    }

    let project_dir = cfg.project.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let project = project::ProjectInfo::detect(&project_dir);

    let password = cfg.password.clone().unwrap_or_else(state::generate_password);
    let state = std::sync::Arc::new(AppState::new(cfg.clone(), port, tmp_dir, project, password));

    // Registration (`service.json`), with backup/restore of an existing one. Refuse to
    // clobber the registration of a live server.
    let mut registration = None;
    if cfg.register {
        match discovery::register(&state) {
            Ok(guard) => registration = Some(guard),
            Err(e) => {
                eprintln!("pi-bridge: {e}");
                eprintln!("pi-bridge: continuing without registration (pass a URL by hand or use --no-register to silence this).");
            }
        }
    }

    // Heartbeats keep every `/api/event` reader under the client's 25 s per-read idle limit.
    let heartbeat_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // the immediate first tick is not a heartbeat
        loop {
            tick.tick().await;
            heartbeat_state.hub.publish("server.heartbeat", serde_json::json!({}));
        }
    });

    let app = api::router(state.clone());
    eprintln!("pi-bridge v{} serving {} (project {})", state.version, state.base_url(), state.project.directory);
    if registration.is_some() {
        eprintln!("pi-bridge: registered at {}", discovery::registration_path_display(&state));
    }
    println!(
        "PI-BRIDGE-READY {}",
        serde_json::json!({
            "url": state.base_url(),
            "password": state.password,
            "pid": std::process::id(),
            "registered": registration.is_some(),
        })
    );

    let shutdown = shutdown_signal();
    let serving = axum::serve(listener, app).with_graceful_shutdown(shutdown);
    let result = serving.await;

    if let Some(guard) = registration {
        guard.restore();
        eprintln!("pi-bridge: registration restored");
    }
    match result {
        Ok(()) => {
            eprintln!("pi-bridge: goodbye");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("pi-bridge: server error: {e}");
            ExitCode::from(1)
        }
    }
}

/// Ctrl-C and SIGTERM, whichever comes first.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
