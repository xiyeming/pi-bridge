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
mod automation;
mod catalog;
mod discovery;
mod hub;
mod forms;
mod permissions;
mod pi_rpc;
mod project;
mod pty;
mod session;
mod shells;
mod state;
mod subagents;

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
    let pi_bin = cfg
        .pi_bin
        .clone()
        .or_else(|| std::env::var("PI_BRIDGE_PI_BIN").ok())
        .unwrap_or_else(|| "pi".to_string());
    let session_dir = cfg.session_dir.clone().unwrap_or_else(state::default_session_dir);
    if let Err(e) = std::fs::create_dir_all(&session_dir) {
        eprintln!("pi-bridge: cannot create session dir {}: {e}", session_dir.display());
        return ExitCode::from(1);
    }
    let default_model = cfg
        .default_model
        .clone()
        .or_else(|| std::env::var("PI_BRIDGE_DEFAULT_MODEL").ok());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let state = std::sync::Arc::new(AppState::new(cfg.clone(), port, tmp_dir, project, password, pi_bin.clone(), session_dir, shutdown_rx.clone()));
    match catalog::Catalog::spawn(&pi_bin, &state.registry.cwd, &state.registry.session_dir, default_model) {
        Ok(catalog) => {
            let _ = state.registry.catalog.set(catalog);
            eprintln!("pi-bridge: catalog child ready");
        }
        Err(e) => eprintln!("pi-bridge: catalog child unavailable ({e}); /api/model will be empty"),
    }
    eprintln!("pi-bridge: pi binary `{pi_bin}`, sessions in {}", state.registry.session_dir.display());
    eprintln!(
        "pi-bridge: extensions: approval={} automation={}",
        state.registry.approval_extension.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "off".into()),
        state.registry.automation_extension.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "off".into()),
    );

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
    // The registration watchdog runs even when the initial register refused (a live
    // competitor owned service.json): once the competitor exits, the bridge takes over.
    // `--no-register` opts out entirely — otherwise a test bridge would fight the real one
    // for service.json forever.
    if cfg.register {
        discovery::keep_registered(&state, shutdown_rx.clone());
    }

    // The automation scheduler: one pass every 30 s (expire, fire what's due, reschedule).
    {
        let hub = state.automations.clone();
        let registry = state.registry.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                hub.tick(&registry);
            }
        });
    }

    // Idle shutdown: once a client has connected and then every SSE stream is gone for
    // `--idle-shutdown` seconds, exit (the desktop closing drops its stream; a clientless
    // bridge has nothing to serve). Disabled with `--idle-shutdown 0`.
    if cfg.idle_shutdown > 0 {
        let watch_state = state.clone();
        let grace = std::time::Duration::from_secs(cfg.idle_shutdown);
        tokio::spawn(async move {
            let mut idle_since: Option<std::time::Instant> = None;
            let mut defer_logged = false;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let active = watch_state.active_streams.load(std::sync::atomic::Ordering::Relaxed);
                let ever = watch_state.ever_connected.load(std::sync::atomic::Ordering::Relaxed);
                if !ever || active > 0 {
                    idle_since = None;
                    defer_logged = false;
                    continue;
                }
                // Never exit mid-turn: process::exit closes every pi child's stdin, and a pi
                // reading EOF dies where it stands — an unfinished turn never reaches the
                // session file, which is exactly the "reopened and lost the last messages"
                // report. A running turn keeps the bridge alive until it settles.
                let running = watch_state
                    .registry
                    .sessions
                    .lock()
                    .map(|sessions| sessions.values().filter(|s| s.is_running()).count())
                    .unwrap_or(0);
                if running > 0 {
                    if !defer_logged {
                        eprintln!("pi-bridge: idle but {running} turn(s) still running; staying up until they settle");
                        defer_logged = true;
                    }
                    idle_since = None;
                    continue;
                }
                let since = idle_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= grace {
                    eprintln!("pi-bridge: no SSE clients for {}s, shutting down", grace.as_secs());
                    std::process::exit(0);
                }
            }
        });
    }

    // Heartbeats keep every `/api/event` reader under the client's 25 s per-read idle limit.
    let heartbeat_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // the immediate first tick is not a heartbeat
        loop {
            tick.tick().await;
            heartbeat_state.registry.hub.publish("server.heartbeat", serde_json::json!({}));
        }
    });

    let app = api::router(state.clone());
    eprintln!("pi-bridge v{} serving {} (project {})", state.version, state.base_url(), state.default_project.directory);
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

    let serving = axum::serve(listener, app).with_graceful_shutdown({
        let shutdown_tx = shutdown_tx.clone();
        async move {
            shutdown_signal().await;
            // End every SSE stream first, or the graceful wait never finishes.
            shutdown_tx.send(true).ok();
            // Give the streams a moment to wind down before serve() reaps connections.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    });
    let result = serving.await;

    // SIGTERM (the launcher's takeover) with turns in flight: exiting closes every pi child's
    // stdin and a pi at EOF dies mid-turn — the unfinished turn never reaches its session file.
    // Wait, capped, for turns to settle. A replacement bridge started meanwhile refuses the
    // registration (a live server owns it) and its watchdog takes over once we exit.
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    loop {
        let running = state
            .registry
            .sessions
            .lock()
            .map(|sessions| sessions.values().filter(|s| s.is_running()).count())
            .unwrap_or(0);
        if running == 0 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("pi-bridge: shutdown wait capped with {running} turn(s) still running");
            break;
        }
        eprintln!("pi-bridge: shutdown deferred: {running} turn(s) still running");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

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
