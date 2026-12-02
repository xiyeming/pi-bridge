//! Shared server state and the CLI configuration.

use std::path::PathBuf;
use std::sync::Arc;

use crate::project::ProjectInfo;
use crate::session::Registry;

/// Everything a request handler needs. Cheap to clone behind `Arc`.
#[derive(Clone)]
pub struct AppState {
    /// The password opencode-kit sends as `Authorization: Basic base64("opencode:<password>")`.
    pub password: String,
    /// The port we bound (OS-assigned when `--port` was 0).
    pub port: u16,
    /// Crate version, reported through `/api/info`.
    pub version: &'static str,
    /// Scratch space for uploads/media (`/api/info`'s `paths.tmp`).
    pub tmp_dir: PathBuf,
    pub hostname: Option<String>,
    /// All projects the bridge knows (the `--project` one plus any added via the desktop).
    pub projects: crate::project::ProjectRegistry,
    /// The startup project (`--project`, else the working directory): the fallback when a
    /// request names no directory.
    pub default_project: ProjectInfo,
    /// Session registry: pi children, event translation, SSE hub.
    pub registry: Arc<Registry>,
    /// Flips true at shutdown so SSE streams end at once (a hanging stream would keep
    /// `with_graceful_shutdown` waiting forever and the `service.json` restore never runs).
    pub shutdown: tokio::sync::watch::Receiver<bool>,
    /// The permission approval loop (pending asks, always-allow memory).
    pub permissions: crate::permissions::PermissionHub,
    /// Persistent PTYs: the desktop's terminal panel.
    pub pty: crate::pty::PtyManager,
    /// Interactive shells (`!command`): the running-work capsule's list and output reads.
    pub shells: crate::shells::ShellHub,
    /// Scheduled prompts/shell commands (docs/automation-mapping.md).
    pub automations: crate::automation::AutomationHub,
    /// Live `/api/event` subscriber count. The idle-shutdown watcher exits the bridge once
    /// every client has been gone for `--idle-shutdown` seconds (the desktop closing drops its
    /// SSE stream; a bridge with no clients has nothing to serve).
    pub active_streams: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Set on the first SSE connection: the idle watcher only arms after a client has been
    /// seen, so a bridge started before its desktop waits indefinitely.
    pub ever_connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// One-shot: the next `/api/info` answers 503. Reserved for a future planned-reconnect
    /// nudge (the session-delete health-cycle experiment was removed: it raced event delivery).
    #[allow(dead_code)]
    pub info_degraded_once: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Bumped to close every SSE stream at once. Reserved alongside `info_degraded_once`.
    #[allow(dead_code)]
    pub sse_epoch_tx: tokio::sync::watch::Sender<u64>,
    #[allow(dead_code)]
    pub sse_epoch_rx: tokio::sync::watch::Receiver<u64>,
    /// The CLI options, carried for discovery (`state_dir`) and later milestones.
    pub config: BridgeConfig,
}

impl AppState {
    #[allow(clippy::too_many_arguments)] // CLI-shaped construction; a config struct would just mirror the fields
    pub fn new(cfg: BridgeConfig, port: u16, tmp_dir: PathBuf, project: ProjectInfo, password: String, pi_bin: String, session_dir: PathBuf, shutdown: tokio::sync::watch::Receiver<bool>) -> Self {
        let tmp_dir = cfg.tmp_dir.clone().unwrap_or(tmp_dir);
        let cwd = PathBuf::from(project.directory.clone());
        let sse_epoch = tokio::sync::watch::channel(0u64);
        let callback_password = password.clone();
        let cfg_session_dir = session_dir.clone();
        let callback_url = format!("http://127.0.0.1:{port}");
        let safe_tools = cfg.safe_tools.clone().unwrap_or_else(|| "read,grep,glob,ls,find,todo".into());
        let approval_extension = cfg.approval_extension.clone();
        // Extension lookup, first hit wins: an explicit flag, `$PI_BRIDGE_EXTENSION_DIR`, the
        // installed layout (`<prefix>/share/pi-bridge/extensions/`, next to `<prefix>/bin/
        // pi-bridge` — the packaged bridge runs with an arbitrary cwd, so the old cwd-relative
        // default silently disabled approvals in production), then `extension/` under the cwd
        // (dev checkouts). pi children resolve `-e` against THEIR cwd, so paths go out absolute.
        fn resolve_extension(explicit: Option<PathBuf>, file_name: &str) -> Option<PathBuf> {
            if let Some(p) = explicit {
                return std::path::absolute(p).ok();
            }
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(dir) = std::env::var("PI_BRIDGE_EXTENSION_DIR") {
                candidates.push(PathBuf::from(dir).join(file_name));
            }
            if let Ok(exe) = std::env::current_exe()
                && let Some(bin) = exe.parent()
                && let Some(prefix) = bin.parent()
            {
                candidates.push(prefix.join("share/pi-bridge/extensions").join(file_name));
            }
            candidates.push(PathBuf::from("extension").join(file_name));
            candidates.into_iter().find(|p| p.exists()).and_then(|p| std::path::absolute(p).ok())
        }
        let resolve_approval = |no: bool, path: Option<PathBuf>| if no { None } else { resolve_extension(path, "pi-bridge-approval.js") };
        let automation_extension = resolve_extension(None, "pi-bridge-automation.js");
        AppState {
            password,
            port,
            version: env!("CARGO_PKG_VERSION"),
            tmp_dir,
            hostname: hostname(),
            projects: {
                let registry = crate::project::ProjectRegistry::default();
                registry.resolve(&project.directory);
                registry
            },
            default_project: project.clone(),
            registry: Registry::new(
                crate::hub::Hub::new(),
                pi_bin,
                cwd,
                session_dir,
                resolve_approval(cfg.no_approval, approval_extension),
                automation_extension,
                callback_url,
                callback_password,
                safe_tools,
            ),
            shutdown,
            permissions: crate::permissions::PermissionHub::default(),
            pty: crate::pty::PtyManager::default(),
            shells: crate::shells::ShellHub::default(),
            automations: crate::automation::AutomationHub::load(&cfg_session_dir),
            active_streams: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ever_connected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            info_degraded_once: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sse_epoch_tx: sse_epoch.0,
            sse_epoch_rx: sse_epoch.1,
            config: cfg,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The one version string everywhere: `/api/info`'s `version` AND the `service.json`
    /// registration's `version`. The desktop's adoption probe
    /// (`sidecar/service.rs probe_result`) requires them to match exactly — any mismatch
    /// makes it spawn its own server instead of adopting us.
    pub fn info_version(&self) -> String {
        format!("pi-bridge/{}", self.version)
    }
}

/// Command-line options.
#[derive(Clone, Debug, Default)]
pub struct BridgeConfig {
    /// Port to bind; `0` (default) lets the OS pick one.
    pub port: u16,
    /// Project directory to expose; defaults to the process's working directory.
    pub project: Option<PathBuf>,
    /// Fixed password (else a fresh one is generated per run).
    pub password: Option<String>,
    /// Write `service.json` (default true; `--no-register` skips it).
    pub register: bool,
    /// Override the XDG state dir holding `opencode/service.json` (tests).
    pub state_dir: Option<PathBuf>,
    /// Override the tmp dir reported via `/api/info` (tests).
    pub tmp_dir: Option<PathBuf>,
    /// pi binary (default: `PI_BRIDGE_PI_BIN` env, else `pi` on PATH).
    pub pi_bin: Option<String>,
    /// Model named first in `/api/model` and as `/api/config`'s configured model
    /// (`provider/model`; default: `PI_BRIDGE_DEFAULT_MODEL` env).
    pub default_model: Option<String>,
    /// Approval extension injected into pi children (`-e`; default
    /// `extension/pi-bridge-approval.js` beside the bridge; `--no-approval` disables).
    pub approval_extension: Option<PathBuf>,
    /// Tools that never need approval (default "read,grep,glob,ls,find,todo").
    pub safe_tools: Option<String>,
    /// `--no-approval`: run children without the permission approval extension.
    pub no_approval: bool,
    /// Seconds with zero SSE clients before the bridge exits (0 = never; default 120).
    pub idle_shutdown: u64,
    /// Where pi children persist their session files (default: `<XDG state>/pi-bridge/sessions`).
    pub session_dir: Option<PathBuf>,
}

impl BridgeConfig {
    pub fn from_args<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut cfg = BridgeConfig { register: true, idle_shutdown: 120, ..Default::default() };
        let mut it = args;
        while let Some(arg) = it.next() {
            let mut value = |name: &str| {
                it.next().ok_or_else(|| format!("{name} needs a value"))
            };
            match arg.as_str() {
                "--port" => {
                    let v = value("--port")?;
                    cfg.port = v.parse::<u16>().map_err(|_| format!("--port: `{v}` is not a port number"))?;
                }
                "--project" => {
                    let v = value("--project")?;
                    let p = PathBuf::from(v);
                    if !p.is_dir() {
                        return Err(format!("--project: `{}` is not a directory", p.display()));
                    }
                    cfg.project = Some(p);
                }
                "--password" => {
                    let v = value("--password")?;
                    if v.is_empty() {
                        return Err("--password: must not be empty".into());
                    }
                    cfg.password = Some(v);
                }
                "--state-dir" => cfg.state_dir = Some(PathBuf::from(value("--state-dir")?)),
                "--tmp-dir" => cfg.tmp_dir = Some(PathBuf::from(value("--tmp-dir")?)),
                "--pi-bin" => cfg.pi_bin = Some(value("--pi-bin")?),
                "--default-model" => cfg.default_model = Some(value("--default-model")?),
                "--approval-extension" => cfg.approval_extension = Some(PathBuf::from(value("--approval-extension")?)),
                "--safe-tools" => cfg.safe_tools = Some(value("--safe-tools")?),
                "--no-approval" => cfg.no_approval = true,
                "--idle-shutdown" => {
                    let v = value("--idle-shutdown")?;
                    cfg.idle_shutdown = v.parse::<u64>().map_err(|_| format!("--idle-shutdown: `{v}` is not a number"))?;
                }
                "--session-dir" => cfg.session_dir = Some(PathBuf::from(value("--session-dir")?)),
                "--no-register" => cfg.register = false,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument `{other}` (try --help)")),
            }
        }
        Ok(cfg)
    }
}

fn print_help() {
    println!(
        "\
pi-bridge — OpenCode Server API compatible front for the pi coding agent

USAGE:
  pi-bridge [OPTIONS]

OPTIONS:
  --port <N>        Port to listen on (default: OS-assigned). Always binds 127.0.0.1.
  --project <DIR>   Project directory to expose (default: current directory).
  --password <S>    Fixed auth password (default: generated per run).
  --no-register     Do not write the opencode `service.json` registration.
  --state-dir <DIR> Override the XDG state dir for `service.json` (tests).
  --tmp-dir <DIR>   Override the tmp dir reported by `/api/info` (tests).
  --pi-bin <PATH>   pi binary (default: $PI_BRIDGE_PI_BIN, else `pi`).
  --default-model <P/M>  Model pinned first in the pickers (default: $PI_BRIDGE_DEFAULT_MODEL).
  --approval-extension <PATH>  Approval extension for pi children.
  --safe-tools <LIST>    Tools never needing approval (default read,grep,glob,ls,find,todo).
  --no-approval          Disable the permission approval flow entirely.
  --idle-shutdown <SECS> Exit after SECS with no SSE clients (default 120; 0 = never).
  --session-dir <DIR> Where pi children store session files.
  -h, --help        This help.

STDOUT carries one machine-readable line:
  PI-BRIDGE-READY {{\"url\":...,\"password\":...,\"pid\":...,\"registered\":...}}
Diagnostics go to stderr."
    );
}

fn hostname() -> Option<String> {
    // Linux: /etc/hostname; macOS: `hostname` (no /etc/hostname); Windows: COMPUTERNAME.
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// A fresh 64-char password from two UUIDv4s (keeps the dependency list small).
pub fn generate_password() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Default pi-session storage: `<XDG_STATE_HOME>/pi-bridge/sessions` (else `~/.local/state/…`).
pub fn default_session_dir() -> PathBuf {
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/")).join(".local").join("state"),
    };
    base.join("pi-bridge").join("sessions")
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

