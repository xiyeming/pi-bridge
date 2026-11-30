//! One pi agent as an RPC subprocess (`pi --mode rpc`): strict JSONL on the child's
//! stdin/stdout, request/response correlation by id, events fanned out to the session runtime.
//!
//! Protocol (pi docs `rpc.md`, `rpc-commands.md`, `json.md`):
//! - command  → `{"id":"req-1","type":"prompt","message":…}` on stdin
//! - response → `{"id":"req-1","type":"response","command":…,"success":…,"data":…}` on stdout
//! - events   → every other record (`agent_start`, `message_update`, `tool_execution_*`, …)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

/// Everything the session runtime learns from the child.
#[derive(Debug)]
pub enum PiEvent {
    /// Any non-response record (agent events).
    Event(serde_json::Value),
    /// The child exited (exit code when known).
    Exited(Option<i32>),
    /// stdout broke.
    Broken(String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PiResponse {
    pub command: String,
    pub success: bool,
    pub data: serde_json::Value,
    pub error: Option<String>,
}

struct Inner {
    req_seq: AtomicU64,
    pending: Mutex<HashMap<String, oneshot::Sender<PiResponse>>>,
    writer: Mutex<Option<mpsc::UnboundedSender<String>>>,
    events: Mutex<Option<mpsc::UnboundedSender<PiEvent>>>,
    exited: Mutex<Option<Child>>,
}

impl Inner {
    fn events_slot(&self) -> Option<mpsc::UnboundedSender<PiEvent>> {
        self.events.lock().map(|e| e.clone()).unwrap_or(None)
    }
}

/// Handle to one live pi RPC child. Cheap to clone.
#[derive(Clone)]
pub struct PiRpc {
    inner: Arc<Inner>,
}

impl PiRpc {
    /// Spawns `pi --mode rpc` in `cwd` and starts its reader/writer tasks.
    /// `extra_env` lands on the child (the approval extension reads its channel config there).
    pub fn spawn(
        pi_bin: &str,
        cwd: &std::path::Path,
        extra_args: &[String],
        extra_env: &[(&str, String)],
    ) -> Result<PiRpc, String> {
        let mut command = Command::new(pi_bin);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command
            .arg("--mode")
            .arg("rpc")
            .args(extra_args)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| format!("spawn {pi_bin}: {e}"))?;

        let stdin = child.stdin.take().ok_or("pi child stdin missing")?;
        let stdout = child.stdout.take().ok_or("pi child stdout missing")?;
        let stderr = child.stderr.take();

        let rpc = PiRpc {
            inner: Arc::new(Inner {
                req_seq: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                writer: Mutex::new(None),
                events: Mutex::new(None),
                exited: Mutex::new(Some(child)),
            }),
        };

        // Writer task: one owner of the child's stdin.
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        *rpc.inner.writer.lock().map_err(|_| "writer poisoned")? = Some(tx);
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // stdout reader: responses resolve waiters, everything else is an event.
        let weak = Arc::downgrade(&rpc.inner);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let Some(inner) = weak.upgrade() else { break };
                        if line.trim().is_empty() {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                            eprintln!("pi-bridge: pi stdout not JSON: {:.200}", line);
                            continue;
                        };
                        if v.get("type").and_then(|t| t.as_str()) == Some("response") {
                            let id = v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_owned();
                            let response = PiResponse {
                                command: v.get("command").and_then(|c| c.as_str()).unwrap_or("").to_owned(),
                                success: v.get("success").and_then(|s| s.as_bool()).unwrap_or(false),
                                data: v.get("data").cloned().unwrap_or(serde_json::Value::Null),
                                error: v.get("error").map(|e| e.to_string()),
                            };
                            let waiter = inner.pending.lock().map(|mut p| p.remove(&id)).unwrap_or(None);
                            if let Some(tx) = waiter {
                                let _ = tx.send(response);
                            }
                        } else if let Some(tx) = inner.events_slot() {
                            let _ = tx.send(PiEvent::Event(v));
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if let Some(inner) = weak.upgrade()
                            && let Some(tx) = inner.events_slot()
                        {
                            let _ = tx.send(PiEvent::Broken(e.to_string()));
                        }
                        break;
                    }
                }
            }
            // The stream ended: reap the child and tell the runtime.
            let Some(inner) = weak.upgrade() else { return };
            let mut child = inner.exited.lock().ok().and_then(|mut guard| guard.take());
            let code = match child.as_mut() {
                Some(child) => child.wait().await.ok().and_then(|s| s.code()),
                None => None,
            };
            if let Some(tx) = inner.events_slot() {
                let _ = tx.send(PiEvent::Exited(code));
            }
        });

        // stderr drain (pi writes diagnostics there; an unread pipe would stall it).
        if let Some(stderr) = stderr {
            let prefix = cwd.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        eprintln!("pi[{prefix}] {line}");
                    }
                }
            });
        }

        Ok(rpc)
    }

    /// Where session-runtime events land. Set once, right after spawn.
    pub fn set_events(&self, tx: mpsc::UnboundedSender<PiEvent>) {
        if let Ok(mut slot) = self.inner.events.lock() {
            *slot = Some(tx);
        }
    }

    /// Kills the child (session rollback / registry eviction).
    pub fn abort_child(&self) {
        if let Ok(mut guard) = self.inner.exited.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.start_kill();
        }
        // Dropping `writer`'s sender would also end the child; keep it simple and explicit.
        if let Ok(mut writer) = self.inner.writer.lock() {
            *writer = None;
        }
    }

    /// Fire-and-forget command: the outcome arrives as events, not a response we wait for
    /// (`compact` can outlive any reasonable request timeout; its events tell the story).
    pub fn send_only(&self, mut command: serde_json::Value) -> Result<(), String> {
        // A record that already carries an `id` (extension_ui_response answers a dialog by
        // its request id) must keep it; only id-less commands get a fresh one.
        if let Some(obj) = command.as_object_mut()
            && obj.get("id").is_none()
        {
            let id = format!("req-{}", self.inner.req_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            obj.insert("id".into(), serde_json::Value::String(id));
        }
        let line = serde_json::to_string(&command).map_err(|e| e.to_string())?;
        let writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| "writer poisoned")?
            .clone()
            .ok_or("pi stdin closed")?;
        writer.send(line).map_err(|_| "pi stdin write failed".to_string())
    }

    /// Sends one command and waits for its response record (20 s cap).
    pub async fn request(&self, command: serde_json::Value) -> Result<PiResponse, String> {
        self.request_with_timeout(command, std::time::Duration::from_secs(20)).await
    }

    /// Same, with a caller-chosen cap (prompt acceptance on a cold child boots extensions for
    /// tens of seconds before pi even reads stdin).
    pub async fn request_with_timeout(
        &self,
        mut command: serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<PiResponse, String> {
        let id = format!("req-{}", self.inner.req_seq.fetch_add(1, Ordering::Relaxed));
        if let Some(obj) = command.as_object_mut() {
            obj.insert("id".into(), serde_json::Value::String(id.clone()));
        }
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .map_err(|_| "pending map poisoned")?
            .insert(id.clone(), tx);
        let line = serde_json::to_string(&command).map_err(|e| e.to_string())?;
        let writer = self
            .inner
            .writer
            .lock()
            .map_err(|_| "writer poisoned")?
            .clone()
            .ok_or("pi stdin closed")?;
        writer.send(line).map_err(|_| "pi stdin write failed")?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => Err("pi dropped the request".into()),
            Err(_) => Err("pi response timed out (20s)".into()),
        }
    }
}
