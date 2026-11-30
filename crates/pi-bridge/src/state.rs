//! Shared server state and the CLI configuration.

use std::path::PathBuf;

use crate::hub::Hub;
use crate::project::ProjectInfo;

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
    /// The one project M0 exposes (the bridge's `--project`, else its working directory).
    pub project: ProjectInfo,
    pub hub: Hub,
    /// The CLI options, carried for discovery (`state_dir`) and later milestones.
    pub config: BridgeConfig,
}

impl AppState {
    pub fn new(cfg: BridgeConfig, port: u16, tmp_dir: PathBuf, project: ProjectInfo, password: String) -> Self {
        let tmp_dir = cfg.tmp_dir.clone().unwrap_or(tmp_dir);
        AppState {
            password,
            port,
            version: env!("CARGO_PKG_VERSION"),
            tmp_dir,
            hostname: hostname(),
            project,
            hub: Hub::new(),
            config: cfg,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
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
}

impl BridgeConfig {
    pub fn from_args<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut cfg = BridgeConfig { register: true, ..Default::default() };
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
  -h, --help        This help.

STDOUT carries one machine-readable line:
  PI-BRIDGE-READY {{\"url\":...,\"password\":...,\"pid\":...,\"registered\":...}}
Diagnostics go to stderr."
    );
}

fn hostname() -> Option<String> {
    #[cfg(unix)]
    {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty())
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

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

