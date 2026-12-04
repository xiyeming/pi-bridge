//! The session runtime: one opencode session ↔ one `pi --mode rpc` child, with the
//! pi→OpenCode event translation and a mirror store that answers `GET …/message` reads.
//!
//! Persistence: the registry maps every opencode session id to its pi session file and is
//! written through to `<session_dir>/registry.json`. On restart the sessions come back "cold"
//! (metadata + transcript rebuilt from the pi JSONL, no live child); the first prompt (or
//! model switch / interrupt) spawns a child and `switch_session`s it onto the stored file, so
//! pi continues with its full history.
//!
//! Translation contract (consumer: `crates/opencode-kit/src/model/transcript.rs` — every
//! record's `data` must carry `sessionID`; assistant-scoped records carry `assistantMessageID`):
//!
//! | pi event                                          | OpenCode SSE record(s) |
//! |---------------------------------------------------|------------------------|
//! | `message_end` role=user                            | `session.user.message` {messageID, text, time.created} |
//! | `message_start` role=assistant                     | `session.step.started` {assistantMessageID, model?} |
//! | `message_update` text_delta{contentIndex,delta}    | (`session.text.started` on new block) + `session.text.delta` {ordinal, delta} |
//! | `message_update` thinking_delta{contentIndex,…}    | `session.reasoning.*` (same shapes) |
//! | `tool_execution_start`{toolCallId,toolName,args}   | `session.tool.called` {id, name, input} |
//! | `tool_execution_update`{toolCallId,partialResult}  | `session.tool.progress` {id, metadata} |
//! | `tool_execution_end`{toolCallId,result,isError}    | `session.tool.success`/`failed` {id, metadata, error?} |
//! | `message_end` role=assistant                       | `session.text/reasoning.ended` per block {ordinal, text} |
//! | `turn_end`                                         | `session.step.ended` {cost, tokens} (or `.failed` on stopReason error) |
//! | `agent_settled`{aborted}                           | `session.execution.succeeded`/`interrupted` (+ top-level `id`, `data.eventID`) |
//!
//! pi messages have no ids, so the bridge mints `msg_<uuid>` ids (pi session entries do have
//! ids — restored transcripts reuse them) and tracks the live assistant message plus a
//! toolCallId→message map (tool executions land after the assistant message ends).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use uuid::Uuid;

use crate::hub::Hub;
use crate::pi_rpc::{PiEvent, PiRpc};

/// `2026-11-30T05-34-28-507Z` 形状的本地时间戳（pi 会话文件命名同款）。
pub(crate) fn chrono_like_timestamp() -> String {
    // 无 chrono 依赖：从 epoch 毫秒推算 UTC 日历（days_from_civil 的逆）。
    let ms = now_ms();
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{h:02}-{mi:02}-{sec:02}-{millis:03}Z")
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// pi session entries timestamp as an ISO-8601 string ("2026-11-30T05:34:28.507Z"); the
/// desktop sorts transcript pages by `time.created`, so these must become real epoch millis
/// (falling back to one shared `now_ms()` scrambled the order and left sessions showing
/// "working" forever).
fn iso_to_ms(value: &serde_json::Value) -> Option<i64> {
    let text = value.as_str()?;
    let digit = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let year = digit(0, 4)?;
    let month = digit(5, 7)?;
    let day = digit(8, 10)?;
    let hour = text.get(11..13).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let minute = text.get(14..16).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let second = text.get(17..19).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let millis = text.get(20..23).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    Some(days_from_civil(year, month, day) * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis)
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`, no chrono dependency).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_shift = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_shift + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", Uuid::new_v4().simple())
}

/// pi usage (flat `cacheRead`/`cacheWrite`/`reasoning`) → the opencode Tokens shape the
/// desktop parses (`opencode-kit/src/model/mod.rs Tokens::parse`: nested `cache.read`/
/// `cache.write`, `reasoning`). Passing pi's raw object through made every cache field parse
/// as 0 and cut the context figure to `input+output` alone.
fn opencode_tokens(usage: &serde_json::Value) -> serde_json::Value {
    let n = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    serde_json::json!({
        "input": n("input"),
        "output": n("output"),
        "reasoning": n("reasoning"),
        "cache": { "read": n("cacheRead"), "write": n("cacheWrite") },
        "cost": usage.get("cost").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn tokens_of(usage: Option<&serde_json::Value>) -> serde_json::Value {
    usage.map(opencode_tokens).unwrap_or(serde_json::Value::Null)
}

/// What the desktop sees for one session (`SessionInfo::parse` shape).
#[derive(Clone)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub directory: String,
    /// Carried for M2 restore; the API reads `state.project.id` directly today.
    #[allow(dead_code)]
    pub project_id: String,
    pub agent: String,
    pub created_ms: i64,
    /// The session's last-used model (providerID, modelID): `GET /api/session/{id}` reports it
    /// and the desktop restores the composer from it.
    pub model: Option<(String, String)>,
    /// Staged revert boundary (messageID): the desktop hides messages after it until commit.
    pub revert_point: Option<String>,
    /// The parent session when this is a subagent's virtual session (`SessionInfo.parent`,
    /// wire key `parentID`): the desktop lists children via `GET /api/session?parentID=…`,
    /// shows them in the running-work capsule, and keeps them out of Home (`parent.is_none()`).
    pub parent: Option<String>,
}

/// How a session spawns its pi children. The weak registry back-reference lets a cold start
/// wire its fresh child into the event loop.
#[derive(Clone)]
pub struct SessionConfig {
    pub pi_bin: String,
    pub cwd: PathBuf,
    pub session_dir: PathBuf,
    /// The approval extension injected with `-e` (None → no approval flow).
    pub approval_extension: Option<PathBuf>,
    /// The automation extension injected with `-e` (None → no `automation` tool).
    pub automation_extension: Option<PathBuf>,
    /// Base URL the injected extension calls back to (`/internal/permission`).
    pub callback_url: String,
    /// Bearer token the extension presents (the bridge password).
    pub callback_token: String,
    /// Tools that never need approval (comma list).
    pub safe_tools: String,
}

/// The live half of a session: its pi child and the session file pi writes.
#[derive(Default)]
struct Runtime {
    pi: Option<PiRpc>,
    pi_session_path: Option<PathBuf>,
    /// The bridge-applied thinking level (pi `set_thinking_level`), reapplied when a cold
    /// session's child warms; `None` keeps pi's own default.
    thinking: Option<String>,
}

pub struct Session {
    pub meta: Mutex<SessionMeta>,
    /// A rename that arrived while the session was cold (`pending_name` mirrors it in the
    /// runtime once a child exists).
    pub pending_name: Mutex<Option<String>>,
    /// Running total cost (USD), summed from step usages; reported as `SessionInfo.cost` and
    /// pushed via `session.usage.updated`.
    pub cost: Mutex<f64>,
    pub config: SessionConfig,
    /// Weak back-reference to the owning registry (patched once the session's Arc exists; a
    /// cold start needs it to wire its fresh child into the event loop).
    config_slot: Mutex<std::sync::Weak<Registry>>,
    runtime: Mutex<Runtime>,
    pub mirror: Mutex<TranscriptMirror>,
    inner: Mutex<SessionInner>,
    /// Prompts parked with `delivery:"queue"`, in admission order (`model/inbox.rs`).
    pub inbox: Mutex<Vec<QueuedPrompt>>,
    /// Last activity (any event for this session), epoch ms: `SessionInfo.time.updated`. The
    /// desktop's page keys and cache freshness ride on it — frozen at creation, a reopened
    /// window trusted its offline copy over the server's newer transcript.
    pub updated_ms: std::sync::atomic::AtomicI64,
}

/// Bridge-side state of the live assistant message.
#[derive(Default)]
struct SessionInner {
    /// The assistant message currently being produced (id).
    live_assistant: Option<String>,
    /// Content blocks of the live assistant, in order: (kind, accumulated text, first-seen ms).
    blocks: Vec<(String, String, i64)>,
    /// toolCallId → the assistant message that asked for it.
    tool_owner: HashMap<String, String>,
    /// Last model seen (providerID, modelID).
    model: Option<(String, String)>,
    /// Whether the last step errored (decides execution.succeeded vs failed).
    step_error: Option<String>,
    /// The running compaction: (evt_id, msg_id) — deltas and the end attach to these ids.
    compaction: Option<(String, String)>,
    /// usage of the live step.
    usage: Option<serde_json::Value>,
    /// Running `subagent` tool calls: callId → its virtual children (vid, last known state).
    /// Drives virtual-session creation and terminal `session.execution.*` transitions.
    subagent_calls: HashMap<String, Vec<(String, crate::subagents::ChildState)>>,
    /// A turn is running (`agent_start` → `agent_settled`): decides whether a prompt with
    /// `delivery:"queue"` parks in the inbox or goes straight to pi.
    running: bool,
}

/// One prompt parked in the session's inbox (`delivery:"queue"` while a turn runs). Its id
/// becomes the user message's id on delivery (`model/inbox.rs`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<(String, String)>,
    /// pi ImageContent blocks (`{type:"image", data, mimeType}`) riding with the prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<serde_json::Value>,
}

/// JSON messages for `GET /api/session/{id}/message`, chronological.
#[derive(Default)]
pub struct TranscriptMirror {
    pub messages: Vec<serde_json::Value>,
    /// Live tool parts in call order: (part json, owning assistant message id).
    pub tool_parts: Vec<(Option<serde_json::Value>, String)>,
}

impl Session {
    fn new(meta: SessionMeta, config: SessionConfig, pi: Option<PiRpc>, pi_session_path: Option<PathBuf>) -> Self {
        let meta_created_ms = meta.created_ms;
        Session {
            meta: Mutex::new(meta),
            cost: Mutex::new(0.0),
            config,
            config_slot: Mutex::new(std::sync::Weak::new()),
            runtime: Mutex::new(Runtime { pi, pi_session_path, thinking: None }),
            pending_name: Mutex::new(None),
            mirror: Mutex::new(TranscriptMirror::default()),
            inner: Mutex::new(SessionInner::default()),
            inbox: Mutex::new(Vec::new()),
            updated_ms: std::sync::atomic::AtomicI64::new(meta_created_ms),
        }
    }

    fn set_registry(&self, registry: std::sync::Weak<Registry>) {
        if let Ok(mut slot) = self.config_slot.lock() {
            *slot = registry;
        }
    }

    /// Re-writes registry.json with the current pi path (called right after a successful
    /// `switch_session` on a cold start, where a capture race could have recorded the child's
    /// fresh session instead of the switched one).
    fn persist_session_path(&self) {
        if let Some(registry) = self.config_slot.lock().ok().and_then(|w| w.upgrade()) {
            registry.persist();
        }
    }

    /// The live child, if any.
    pub fn pi(&self) -> Option<PiRpc> {
        self.runtime.lock().ok().and_then(|r| r.pi.clone())
    }

    /// The session file pi writes (known shortly after the child boots).
    pub fn pi_session_path(&self) -> Option<PathBuf> {
        self.runtime.lock().ok().and_then(|r| r.pi_session_path.clone())
    }

    /// The bridge-applied thinking level (pi `set_thinking_level`); `None` keeps pi's default.
    pub fn thinking_level(&self) -> Option<String> {
        self.runtime.lock().ok().and_then(|r| r.thinking.clone())
    }

    /// Records the thinking level applied for this session (also applied to a child when it
    /// warms, so a cold restore keeps the choice).
    pub fn set_thinking_level(&self, level: Option<String>) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.thinking = level;
        }
        if let Some(registry) = self.config_slot.lock().ok().and_then(|w| w.upgrade()) {
            registry.persist();
        }
    }

    /// Detaches the live child without touching the stored session path: used by native fork,
    /// where the child now belongs to the fork and this session must respawn on its own file.
    pub fn detach_child(&self) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.pi = None;
        }
    }

    fn set_pi(&self, pi: PiRpc, pi_session_path: Option<PathBuf>) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.pi = Some(pi);
            if let Some(path) = pi_session_path {
                runtime.pi_session_path = Some(path);
            }
        }
    }

    /// The child for a real request: spawns (and `switch_session`s onto the stored file) when
    /// this session came back cold from a restart.
    pub async fn ensure_live(&self) -> Result<PiRpc, String> {
        if let Some(pi) = self.pi() {
            return Ok(pi);
        }
        // Virtual subagent sessions have no pi child to (re)spawn: their transcript comes from
        // the parent's `subagent` tool call, and prompting/interrupting them is meaningless.
        if self.meta.lock().map(|m| m.parent.is_some()).unwrap_or(false) {
            return Err("a subagent's session is driven by its parent; it takes no direct input".into());
        }
        let (args, env) = {
            let config = &self.config;
            let session_id = self.meta.lock().map(|m| m.id.clone()).unwrap_or_default();
            let mut env: Vec<(String, String)> = vec![
                ("PI_BRIDGE_SESSION_ID".to_string(), session_id),
                ("PI_BRIDGE_CALLBACK_TOKEN".to_string(), config.callback_token.clone()),
                ("PI_BRIDGE_SAFE_TOOLS".to_string(), config.safe_tools.clone()),
            ];
            let mut args = vec![
                "--session-dir".to_string(),
                config.session_dir.display().to_string(),
            ];
            if let Some(ext) = &config.approval_extension {
                args.push("-e".to_string());
                args.push(ext.display().to_string());
            }
            if let Some(ext) = &config.automation_extension {
                args.push("-e".to_string());
                args.push(ext.display().to_string());
            }
            if config.approval_extension.is_some() || config.automation_extension.is_some() {
                env.push(("PI_BRIDGE_CALLBACK_URL".to_string(), config.callback_url.clone()));
            }
            (args, env)
        };
        let env_refs: Vec<(&str, String)> = env.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let cwd = self.meta.lock().map(|m| std::path::PathBuf::from(&m.directory)).unwrap_or_else(|_| self.config.cwd.clone());
        let pi = PiRpc::spawn(&self.config.pi_bin, &cwd, &args, &env_refs)?;
        let stored = self.pi_session_path();
        if let Some(path) = &stored {
            let switch = pi
                .request(serde_json::json!({ "type": "switch_session", "sessionPath": path.display().to_string() }))
                .await?;
            eprintln!(
                "pi-bridge: switch_session({}) success={} cancelled={:?} error={:?}",
                path.display(),
                switch.success,
                switch.data.get("cancelled"),
                switch.error
            );
            if !switch.success {
                return Err("pi refused to load the stored session".into());
            }
            // The stored path is authoritative post-switch; persist NOW so the boot-time
            // capture task (which races the switch and can read the child's fresh session id)
            // cannot overwrite it with the wrong file.
            self.persist_session_path();
        }
        self.set_pi(pi.clone(), None);
        // Without this wiring the fresh child's replies never reach SSE or the mirror.
        let weak = self.config_slot.lock().map(|g| g.clone()).unwrap_or_else(|_| std::sync::Weak::new());
        if let Some(registry) = weak.upgrade()
            && let Ok(meta) = self.meta.lock()
        {
            registry.wire_events(&meta.id, &pi);
        }
        // A cold child loads the user's packages for tens of seconds before it reads stdin;
        // block until it answers `get_state`, so the caller's first real command lands on a
        // ready pi instead of racing the boot.
        for _ in 0..45 {
            if let Ok(state) = pi.request(serde_json::json!({ "type": "get_state" })).await
                && state.success {
                    // Reapply what the session had before it went cold: the bridge-applied
                    // thinking level, and a rename that arrived while no child was running.
                    let thinking = self.runtime.lock().ok().and_then(|rt| rt.thinking.clone());
                    if let Some(level) = thinking {
                        if let Ok(resp) = pi
                            .request(serde_json::json!({ "type": "set_thinking_level", "level": level }))
                            .await
                            && !resp.success
                        {
                            eprintln!(
                                "pi-bridge: session {} reapply thinking {level} failed: {:?}",
                                self.meta.lock().map(|m| m.id.clone()).unwrap_or_default(),
                                resp.error
                            );
                        }
                    }
                    let name = self.pending_name.lock().ok().and_then(|n| n.clone());
                    if let Some(name) = name {
                        let _ = pi.send_only(serde_json::json!({ "type": "set_session_name", "name": name }));
                        if let Ok(mut slot) = self.pending_name.lock() {
                            *slot = None;
                        }
                    }
                    return Ok(pi);
                }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        Err("pi agent did not become ready within 45s".into())
    }

    /// Whether a turn is running (pi `agent_start` → `agent_settled`).
    pub fn is_running(&self) -> bool {
        self.inner.lock().map(|inner| inner.running).unwrap_or(false)
    }

    /// Appends the user bubble; `false` when the id is already there (a desktop retry of the
    /// same prompt must not mint a second bubble).
    /// Appends the user bubble; `false` when the id is already there (a desktop retry of the
    /// same prompt must not mint a second bubble). With display attachments (`{type:"file", mime, name, data}`):
    /// the desktop renders a sent image from these after a refetch (`parse_attachments` on the
    /// message's `files`), else a reopened window shows a broken-image placeholder.
    pub fn push_user_message_with_files(&self, id: &str, text: &str, files: &[serde_json::Value]) -> bool {
        if let Ok(mut mirror) = self.mirror.lock() {
            if mirror.messages.iter().any(|m| m.get("id").and_then(|i| i.as_str()) == Some(id)) {
                return false;
            }
            let mut message = serde_json::json!({
                "id": id,
                "type": "user",
                "text": text,
                "time": { "created": now_ms() },
            });
            if !files.is_empty() {
                message["files"] = serde_json::Value::Array(files.to_vec());
            }
            mirror.messages.push(message);
        } else {
            return false;
        }
        // Never hold `meta` across persist_mirror: it locks meta itself (std Mutex isn't
        // reentrant — the first version deadlocked the inbox test).
        let sid = self.meta.lock().ok().map(|m| m.id.clone());
        if let (Some(registry), Some(sid)) = (self.config_slot.lock().ok().and_then(|w| w.upgrade()), sid) {
            registry.persist_mirror(&sid);
        }
        true
    }

    fn assistant_json(&self, inner: &SessionInner, id: &str, completed: bool) -> serde_json::Value {
        let mut content = Vec::new();
        let ended_at = now_ms();
        for (kind, text, started_at) in &inner.blocks {
            let part = if kind == "text" {
                serde_json::json!({ "type": "text", "text": text })
            } else {
                // `time.completed` is what flips the timeline row from "思考中" to
                // "已思考 N 秒" (`Step::thought`: secs need both created and completed).
                let time = if completed {
                    serde_json::json!({ "created": started_at, "completed": ended_at.max(*started_at) })
                } else {
                    serde_json::json!({ "created": started_at })
                };
                serde_json::json!({ "type": "reasoning", "text": text, "time": time })
            };
            content.push(part);
        }
        // Tool parts from executed calls, in call order.
        if let Ok(mirror) = self.mirror.lock() {
            for tool in &mirror.tool_parts {
                if tool.1 == id
                    && let Some(p) = tool.0.clone()
                {
                    content.push(p);
                }
            }
        }
        let time = serde_json::json!({
            "created": now_ms(),
            "completed": completed.then(now_ms),
        });
        // message.model parses via `ModelRef::parse` — key is `id`, not `modelID`.
        let mut model = serde_json::Value::Null;
        if let Some((provider, id)) = &inner.model {
            model = serde_json::json!({ "providerID": provider, "id": id });
        }
        let tokens = tokens_of(inner.usage.as_ref());
        let cost = inner
            .usage
            .as_ref()
            .and_then(|u| u.pointer("/cost/total"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let error = inner.step_error.clone().map(|m| serde_json::json!({ "message": m })).unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "id": id,
            "type": "assistant",
            "content": content,
            "model": model,
            "time": time,
            "cost": cost,
            "tokens": tokens,
            "error": error,
        })
    }
}

/// PubSub + registry shared by the API handlers and the pi event tasks.
pub struct Registry {
    pub hub: Hub,
    pub sessions: Mutex<HashMap<String, Arc<Session>>>,
    pub pi_bin: String,
    pub cwd: PathBuf,
    pub session_dir: PathBuf,
    /// Set once at boot: the model/provider catalog child (`/api/model`, `/api/provider`).
    pub catalog: std::sync::OnceLock<crate::catalog::Catalog>,
    /// The approval extension injected with `-e` (None → no approval flow).
    pub approval_extension: Option<PathBuf>,
    /// The automation extension injected with `-e` (None → no `automation` tool).
    pub automation_extension: Option<PathBuf>,
    /// Base URL the injected extension calls back to (`/internal/permission`).
    pub callback_url: String,
    /// Bearer token the extension presents (the bridge password).
    pub callback_token: String,
    /// Tools that never need approval.
    pub safe_tools: String,
    /// Interactive forms: pi extension-UI dialogs surfaced to the desktop.
    pub forms: crate::forms::FormHub,
}

impl Registry {
    /// SessionConfig for children this registry spawns.
    fn session_config(&self) -> SessionConfig {
        SessionConfig {
            pi_bin: self.pi_bin.clone(),
            cwd: self.cwd.clone(),
            session_dir: self.session_dir.clone(),
            approval_extension: self.approval_extension.clone(),
            automation_extension: self.automation_extension.clone(),
            callback_url: self.callback_url.clone(),
            callback_token: self.callback_token.clone(),
            safe_tools: self.safe_tools.clone(),
        }
    }

    /// The pi child launch line: session dir plus, when configured, the approval extension.
    /// `session_id` rides along so the injected extension knows whom it serves.
    fn child_launch_config(&self, session_id: &str) -> (Vec<String>, Vec<(String, String)>) {
        let mut args = vec![
            "--session-dir".to_string(),
            self.session_dir.display().to_string(),
        ];
        let mut env: Vec<(String, String)> = vec![
            ("PI_BRIDGE_SESSION_ID".to_string(), session_id.to_string()),
            ("PI_BRIDGE_CALLBACK_TOKEN".to_string(), self.callback_token.clone()),
            ("PI_BRIDGE_SAFE_TOOLS".to_string(), self.safe_tools.clone()),
        ];
        if let Some(ext) = &self.approval_extension {
            args.push("-e".to_string());
            args.push(ext.display().to_string());
        }
        if let Some(ext) = &self.automation_extension {
            args.push("-e".to_string());
            args.push(ext.display().to_string());
        }
        if self.approval_extension.is_some() || self.automation_extension.is_some() {
            env.push(("PI_BRIDGE_CALLBACK_URL".to_string(), self.callback_url.clone()));
        }
        // Test hook: an extra extension for every child (form/dialog flow tests).
        if let Ok(extra) = std::env::var("PI_BRIDGE_EXTRA_EXTENSION")
            && !extra.is_empty()
        {
            args.push("-e".to_string());
            args.push(extra);
        }
        (args, env)
    }
}

/// One row of `registry.json`.
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedSession {
    id: String,
    title: String,
    agent: String,
    directory: String,
    created_ms: i64,
    /// The pi session file; empty until the child first reported it.
    #[serde(default)]
    pi_path: String,
    #[serde(default)]
    model_provider: String,
    #[serde(default)]
    model_id: String,
    /// Subagent virtual sessions keep their parent across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    /// The bridge-applied thinking level (pi `set_thinking_level`); empty for pi's default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    thinking: String,
}

impl Registry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hub: Hub,
        pi_bin: String,
        cwd: PathBuf,
        session_dir: PathBuf,
        approval_extension: Option<PathBuf>,
        automation_extension: Option<PathBuf>,
        callback_url: String,
        callback_token: String,
        safe_tools: String,
    ) -> Arc<Self> {
        let registry = Registry {
            hub,
            sessions: Mutex::new(HashMap::new()),
            pi_bin,
            cwd,
            session_dir,
            catalog: std::sync::OnceLock::new(),
            approval_extension,
            automation_extension,
            callback_url,
            callback_token,
            safe_tools,
            forms: crate::forms::FormHub::default(),
        };
        let registry = Arc::new(registry);
        registry.restore_cold_sessions();
        registry.restore_inboxes();
        registry
    }

    fn registry_file(&self) -> PathBuf {
        self.session_dir.join("registry.json")
    }

    /// Where a virtual subagent session's final transcript is kept (its mirror can't be
    /// rebuilt from a pi session file the way real sessions' can).
    fn virtual_transcript_file(&self, vid: &str) -> PathBuf {
        self.session_dir.join("virtual").join(format!("{vid}.json"))
    }

    /// Where a session's live mirror is persisted. The mirror is the display truth: its ids
    /// (desktop-minted prompt ids adopted at send time) can't be reproduced by rebuilding from
    /// the pi file, so a rebuild after restart minted NEW ids for the same messages and the
    /// desktop's merge — keyed by id — showed both copies (the duplicated, half-broken image
    /// message). Loading the persisted mirror keeps every id stable across restarts.
    fn mirror_file(&self, sid: &str) -> PathBuf {
        self.session_dir.join("mirrors").join(format!("{sid}.json"))
    }

    /// Persists a session's mirror (best effort; called at turn end and on user messages).
    pub fn persist_mirror(&self, sid: &str) {
        let Some(session) = self.session(sid) else { return };
        if session.meta.lock().map(|m| m.parent.is_some()).unwrap_or(false) {
            return; // virtual children persist via persist_virtual_transcript
        }
        let Ok(mirror) = session.mirror.lock() else { return };
        let path = self.mirror_file(sid);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(body) = serde_json::to_string(&mirror.messages) {
            let _ = std::fs::write(path, body);
        }
    }

    /// Persists a virtual child's current mirror (best effort).
    fn persist_virtual_transcript(&self, vid: &str, session: &Session) {
        let Ok(mirror) = session.mirror.lock() else { return };
        let path = self.virtual_transcript_file(vid);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(body) = serde_json::to_string(&mirror.messages) {
            let _ = std::fs::write(path, body);
        }
    }

    /// Writes `<session_dir>/registry.json` (best effort; a failure only loses restores).
    pub fn persist(&self) {
        let Ok(sessions) = self.sessions.lock() else { return };
        let rows: Vec<PersistedSession> = sessions
            .values()
            .filter_map(|s| {
                let meta = s.meta.lock().ok()?;
                Some(PersistedSession {
                    id: meta.id.clone(),
                    title: meta.title.clone(),
                    agent: meta.agent.clone(),
                    directory: meta.directory.clone(),
                    created_ms: meta.created_ms,
                    pi_path: s.pi_session_path().map(|p| p.display().to_string()).unwrap_or_default(),
                    model_provider: meta.model.as_ref().map(|m| m.0.clone()).unwrap_or_default(),
                    model_id: meta.model.as_ref().map(|m| m.1.clone()).unwrap_or_default(),
                    thinking: s.thinking_level().unwrap_or_default(),
                    parent: meta.parent.clone(),
                })
            })
            .collect();
        if let Ok(body) = serde_json::to_string_pretty(&rows) {
            let _ = std::fs::write(self.registry_file(), body);
        }
    }

    /// Rebuilds cold sessions from `registry.json` + the pi session files.
    fn restore_cold_sessions(self: &Arc<Self>) {
        let Ok(text) = std::fs::read_to_string(self.registry_file()) else { return };
        let registry_arc = self.clone();
        let Ok(rows) = serde_json::from_str::<Vec<PersistedSession>>(&text) else {
            eprintln!("pi-bridge: registry.json unreadable; starting without restored sessions");
            return;
        };
        let mut restored = 0;
        for row in rows {
            let config = self.session_config();
            let session = Arc::new(Session::new(
                SessionMeta {
                    id: row.id.clone(),
                    title: row.title.clone(),
                    directory: row.directory.clone(),
                    project_id: String::new(),
                    agent: row.agent.clone(),
                    created_ms: row.created_ms,
                    model: (!row.model_provider.is_empty()).then(|| (row.model_provider.clone(), row.model_id.clone())),
                    revert_point: None,
                    parent: row.parent.clone(),
                },
                config,
                None,
                (!row.pi_path.is_empty()).then(|| PathBuf::from(&row.pi_path)),
            ));
            if !row.thinking.is_empty() {
                session.set_thinking_level(Some(row.thinking.clone()));
            }
            // The persisted mirror is authoritative (stable ids, shell notes, full history);
            // the pi-file rebuild is the fallback for sessions that predate it.
            let mirror_restored = std::fs::read_to_string(self.mirror_file(&row.id))
                .ok()
                .and_then(|text| serde_json::from_str::<Vec<serde_json::Value>>(&text).ok())
                .filter(|messages| !messages.is_empty())
                .map(|messages| {
                    if let Ok(mut mirror) = session.mirror.lock() {
                        mirror.messages = messages;
                    }
                })
                .is_some();
            if mirror_restored {
                // The mirror's assistant messages carry their costs; sum them back.
                let total: f64 = session
                    .mirror
                    .lock()
                    .map(|m| m.messages.iter().filter_map(|msg| msg.get("cost").and_then(|c| c.as_f64())).sum())
                    .unwrap_or(0.0);
                if let Ok(mut cost) = session.cost.lock() {
                    *cost = total;
                }
            } else if let Some(path) = session.pi_session_path() {
                let found = session.rebuild_mirror_from_pi_file(&path);
                if !found {
                    eprintln!("pi-bridge: pi session file missing for {}; transcript starts empty", row.id);
                }
            } else if row.parent.is_some() {
                // A virtual subagent session: its transcript was persisted at finalization.
                if let Ok(text) = std::fs::read_to_string(self.virtual_transcript_file(&row.id))
                    && let Ok(messages) = serde_json::from_str::<Vec<serde_json::Value>>(&text)
                    && let Ok(mut mirror) = session.mirror.lock()
                {
                    mirror.messages = messages;
                }
            }
            if let Ok(mut sessions) = self.sessions.lock() {
                sessions.insert(row.id.clone(), session.clone());
            }
            // Now that the Arc exists, give the session its registry back-reference.
            session.set_registry(Arc::downgrade(&registry_arc));
            restored += 1;
        }
        if restored > 0 {
            eprintln!("pi-bridge: restored {restored} session(s) from {}", self.registry_file().display());
        }
    }

    /// Spawns the pi child, wires the event task, returns the new session. `wanted_id` is the
    /// desktop's client-minted session id (`create_session_as`) — adopt it when given, because
    /// its very next request is `POST /api/session/{that-id}/prompt`.
    pub fn create_session(self: &Arc<Self>, wanted_id: Option<&str>, directory: &str, agent: &str) -> Result<Arc<Session>, String> {
        let session_id = wanted_id.map(str::to_owned).unwrap_or_else(|| new_id("ses_"));
        let config = self.session_config();
        let (args, env) = self.child_launch_config(&session_id);
        let env_refs: Vec<(&str, String)> = env.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        // The child runs in the SESSION's directory (multi-project: each project its own cwd).
        let cwd = std::path::PathBuf::from(directory);
        let pi = PiRpc::spawn(&self.pi_bin, &cwd, &args, &env_refs)?;
        let meta = SessionMeta {
            id: session_id,
            title: "New session".into(),
            directory: directory.to_owned(),
            project_id: String::new(),
            agent: agent.to_owned(),
            created_ms: now_ms(),
            model: None,
            revert_point: None,
            parent: None,
        };
        let session = Arc::new(Session::new(meta.clone(), config, Some(pi.clone()), None));
        session.set_registry(Arc::downgrade(self));
        self.sessions.lock().map_err(|_| "registry poisoned")?.insert(meta.id.clone(), session.clone());
        self.wire_events(&meta.id, &pi);
        self.persist();
        Ok(session)
    }

    /// Returns the virtual session for a subagent child, creating it on first sight. Virtual
    /// sessions have no pi child: their transcript is synthesized from the `subagent` tool's
    /// structured progress (`subagents.rs`) and their lifecycle from `session.execution.*`
    /// events published by [`Registry::sync_subagent_children`].
    fn ensure_virtual_session(self: &Arc<Self>, parent_sid: &str, vid: &str, title: &str, agent: &str) -> Option<(Arc<Session>, bool)> {
        if let Some(existing) = self.session(vid) {
            return Some((existing, false));
        }
        let parent = self.session(parent_sid)?;
        let parent_meta = parent.meta.lock().ok()?.clone();
        let meta = SessionMeta {
            id: vid.to_owned(),
            title: title.to_owned(),
            directory: parent_meta.directory.clone(),
            project_id: String::new(),
            agent: agent.to_owned(),
            created_ms: now_ms(),
            model: None,
            revert_point: None,
            parent: Some(parent_sid.to_owned()),
        };
        let session = Arc::new(Session::new(meta, self.session_config(), None, None));
        session.set_registry(Arc::downgrade(self));
        self.sessions.lock().ok()?.insert(vid.to_owned(), session.clone());
        self.persist();
        Some((session, true))
    }

    /// Reconciles the virtual children of one `subagent` tool call with a fresh `details`
    /// snapshot: creates sessions for new children (`session.created` + `execution.started`),
    /// refreshes running transcripts, publishes terminal transitions, and links the parent's
    /// tool part to the first child (`metadata.sessionID`, what the desktop's task row opens).
    fn sync_subagent_children(self: &Arc<Self>, parent_sid: &str, call_id: &str, details: &serde_json::Value) {
        let rows = crate::subagents::rows_from_details(details);
        if rows.is_empty() {
            return;
        }
        let Some(parent) = self.session(parent_sid) else { return };
        for (n, row) in rows.iter().enumerate() {
            let vid = crate::subagents::virtual_id(parent_sid, call_id, &row.key);
            let Some((child, created)) = self.ensure_virtual_session(parent_sid, &vid, &row.label, &row.agent) else { continue };
            if created {
                // `publish(&vid, …)` stamps sessionID=vid; the desktop's `apply_created` reads
                // the child id from there and the parent from `data.parentID`.
                self.publish(&vid, "session.created", serde_json::json!({
                    "parentID": parent_sid,
                    "title": row.label,
                }));
                self.publish(&vid, "session.execution.started", serde_json::json!({}));
                // The desktop's task row opens the child named by `metadata.sessionID`
                // (`model::subagent_session`); only the first child links (one row, one target).
                if n == 0
                    && let Ok(mut mirror) = parent.mirror.lock()
                    && let Some((part, _)) = mirror.tool_parts.iter_mut().find(|(p, _)| {
                        p.as_ref().and_then(|p| p.get("id")).and_then(|i| i.as_str()) == Some(call_id)
                    })
                    && let Some(part) = part.as_mut()
                {
                    part["state"]["metadata"]["sessionID"] = serde_json::Value::String(vid.clone());
                }
            }
            // Refresh the running view (cheap: one synthetic message, replaced at the end).
            if !row.state.terminal()
                && let Ok(mut mirror) = child.mirror.lock()
            {
                let created_ms = child.meta.lock().map(|m| m.created_ms).unwrap_or_else(|_| now_ms());
                *mirror = TranscriptMirror { messages: crate::subagents::running_mirror(row, &vid, created_ms), tool_parts: Vec::new() };
            }
            // Terminal transition: publish exactly once per child.
            let previous = parent
                .inner
                .lock()
                .ok()
                .and_then(|mut inner| {
                    let calls = &mut inner.subagent_calls;
                    let entry = calls.entry(call_id.to_owned()).or_default();
                    let prev = entry.iter().find(|(v, _)| v == &vid).map(|(_, s)| *s);
                    match prev {
                        Some(_) => {
                            for slot in entry.iter_mut() {
                                if slot.0 == vid {
                                    slot.1 = row.state;
                                }
                            }
                        }
                        None => entry.push((vid.clone(), row.state)),
                    }
                    prev
                });
            if row.state.terminal() && previous != Some(row.state) {
                let ty = match row.state {
                    crate::subagents::ChildState::Completed => "session.execution.succeeded",
                    crate::subagents::ChildState::Failed => "session.execution.failed",
                    _ => "session.execution.interrupted",
                };
                // An object, not Null: `publish` stamps sessionID into object data only.
                self.publish(&vid, ty, serde_json::json!({}));
            }
        }
    }

    /// Finalizes a `subagent` tool call: every child still marked running settles (the tool
    /// ended, so nothing is), and the final transcripts replace the synthesized running views —
    /// from the child's own pi session file when one was reported (highest fidelity), else
    /// from `results[].messages`.
    fn finish_subagent_call(self: &Arc<Self>, parent_sid: &str, call_id: &str, result: &serde_json::Value, is_error: bool) {
        let children = self
            .session(parent_sid)
            .and_then(|parent| parent.inner.lock().ok().and_then(|mut inner| inner.subagent_calls.remove(call_id)))
            .unwrap_or_default();
        let details = result.get("details").cloned().unwrap_or(serde_json::Value::Null);
        let rows = crate::subagents::rows_from_details(&details);
        let results = details.get("results").and_then(|r| r.as_array()).cloned().unwrap_or_default();
        for (vid, last) in &children {
            let row = rows.iter().find(|r| crate::subagents::virtual_id(parent_sid, call_id, &r.key) == *vid);
            let state = if last.terminal() {
                *last
            } else if is_error {
                crate::subagents::ChildState::Failed
            } else {
                row.map(|r| r.state).filter(|s| s.terminal()).unwrap_or(crate::subagents::ChildState::Completed)
            };
            if let Some(child) = self.session(vid) {
                // Final transcript: session file > results[].messages > keep the running view.
                let rebuilt = row
                    .and_then(|r| r.session_file.as_ref())
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.exists())
                    .map(|path| child.rebuild_mirror_from_pi_file(&path))
                    .unwrap_or(false);
                if !rebuilt
                    && let Some(messages) = results.iter().find_map(|r| r.get("messages").and_then(|m| m.as_array()))
                    && let Ok(mut mirror) = child.mirror.lock()
                {
                    *mirror = TranscriptMirror { messages: crate::subagents::messages_to_mirror(messages, vid), tool_parts: Vec::new() };
                }
            }
            if !last.terminal() {
                let ty = match state {
                    crate::subagents::ChildState::Completed => "session.execution.succeeded",
                    crate::subagents::ChildState::Failed => "session.execution.failed",
                    _ => "session.execution.interrupted",
                };
                self.publish(vid, ty, serde_json::json!({}));
            }
            if let Some(child) = self.session(vid) {
                // No better transcript materialized (e.g. the tool errored before any child
                // output): replace the "(running…)" view with an honest terminal note.
                let stale = child
                    .mirror
                    .lock()
                    .ok()
                    .and_then(|m| m.messages.first().and_then(|msg| msg.get("id")).and_then(|i| i.as_str()).map(|i| i.ends_with("_live")))
                    .unwrap_or(false);
                if stale
                    && let Ok(mut mirror) = child.mirror.lock()
                    && let Some(msg) = mirror.messages.first_mut()
                {
                    let note = match state {
                        crate::subagents::ChildState::Completed => "(finished)",
                        crate::subagents::ChildState::Failed => "(failed — see the tool result in the parent session)",
                        _ => "(stopped)",
                    };
                    let text = msg.pointer("/content/0/text").and_then(|t| t.as_str()).unwrap_or("").to_owned();
                    let text = text.replace("(running…)", note);
                    let text = if text.contains(note) { text } else { format!("{text}\n\n{note}") };
                    msg["content"][0]["text"] = serde_json::Value::String(text);
                }
                self.persist_virtual_transcript(vid, &child);
            }
        }
        self.persist();
    }

    /// Parks a prompt in the session's inbox (`delivery:"queue"` while a turn runs) and
    /// announces it (`session.inbox.enqueued`, `model/inbox.rs`'s `parse_inbox_item` shape).
    pub fn queue_prompt(self: &Arc<Self>, sid: &str, item: QueuedPrompt) {
        let Some(session) = self.session(sid) else { return };
        if let Ok(mut inbox) = session.inbox.lock() {
            inbox.push(item.clone());
        }
        self.persist_inboxes();
        self.publish(sid, "session.inbox.enqueued", serde_json::json!({
            "inboxID": item.id,
            "item": {
                "type": "user",
                "payload": { "text": item.text },
                "delivery": "queue",
            },
        }));
    }

    /// Removes a parked prompt (`DELETE …/inbox/{item}`); `true` when it existed.
    pub fn cancel_queued(self: &Arc<Self>, sid: &str, item: &str) -> bool {
        let removed = self.session(sid).and_then(|session| {
            let mut inbox = session.inbox.lock().ok()?;
            let at = inbox.iter().position(|q| q.id == item)?;
            Some(inbox.remove(at))
        });
        if removed.is_some() {
            self.persist_inboxes();
            self.publish(sid, "session.inbox.cancelled", serde_json::json!({ "inboxID": item }));
        }
        removed.is_some()
    }

    /// Empties the parked queue (`/clear-queue`): every item leaves as `session.inbox.cancelled`.
    /// Returns how many were parked. pi-side steering/follow-up entries are cleared by the
    /// command handler via the RPC `clear_queue`.
    pub fn clear_all_queued(self: &Arc<Self>, sid: &str) -> usize {
        let Some(session) = self.session(sid) else { return 0 };
        let drained: Vec<QueuedPrompt> = session
            .inbox
            .lock()
            .map(|mut inbox| std::mem::take(&mut *inbox))
            .unwrap_or_default();
        let count = drained.len();
        if count > 0 {
            self.persist_inboxes();
            for item in drained {
                self.publish(sid, "session.inbox.cancelled", serde_json::json!({ "inboxID": item.id }));
            }
        }
        count
    }

    /// Delivers the next parked prompt, if any: the inbox item leaves (`session.inbox.delivered`),
    /// its user bubble lands, and the prompt goes to pi. Called when a turn settles on its own.
    pub fn deliver_next_queued(self: &Arc<Self>, sid: &str) {
        let Some(session) = self.session(sid) else { return };
        let next = session.inbox.lock().ok().and_then(|mut inbox| {
            if inbox.is_empty() { None } else { Some(inbox.remove(0)) }
        });
        let Some(item) = next else { return };
        self.persist_inboxes();
        self.publish(sid, "session.inbox.delivered", serde_json::json!({ "inboxID": item.id }));
        let display: Vec<serde_json::Value> = item.images.iter().map(|img| {
            let mime = img.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png");
            serde_json::json!({ "type": "file", "mime": mime, "name": "image", "data": img.get("data").cloned().unwrap_or(serde_json::Value::Null) })
        }).collect();
        if session.push_user_message_with_files(&item.id, &item.text, &display) {
            session.set_title_if_new(&item.text);
            self.publish(sid, "session.user.message", serde_json::json!({
                "messageID": item.id,
                "text": item.text,
                "time": { "created": now_ms() },
            }));
        }
        let reg = self.clone();
        let sid = sid.to_owned();
        tokio::spawn(async move {
            let Some(session) = reg.session(&sid) else { return };
            if let Some((provider, model_id)) = &item.model
                && let Ok(pi) = session.ensure_live().await
            {
                let _ = pi
                    .request(serde_json::json!({ "type": "set_model", "provider": provider, "modelId": model_id }))
                    .await;
            }
            let Ok(pi) = session.ensure_live().await else {
                eprintln!("pi-bridge: queued prompt delivery failed for {sid}: no pi child");
                return;
            };
            // A settled turn is idle, but a racing fresh prompt may have started one: steer then.
            let mut cmd = serde_json::json!({ "type": "prompt", "message": item.text });
            if !item.images.is_empty() {
                cmd["images"] = serde_json::Value::Array(item.images.clone());
            }
            match pi.request_with_timeout(cmd, std::time::Duration::from_secs(60)).await {
                Ok(resp) if resp.success => {}
                Ok(resp) if resp.error.as_deref().map(|e| e.contains("already processing")).unwrap_or(false) => {
                    let _ = pi
                        .request(serde_json::json!({ "type": "prompt", "message": item.text, "streamingBehavior": "steer" }))
                        .await;
                }
                Ok(resp) => eprintln!("pi-bridge: queued prompt rejected for {sid}: {:?}", resp.error),
                Err(e) => eprintln!("pi-bridge: queued prompt delivery error for {sid}: {e}"),
            }
        });
    }

    /// `<session_dir>/inbox.json`: parked prompts by session, so a bridge restart keeps them.
    fn inbox_file(&self) -> PathBuf {
        self.session_dir.join("inbox.json")
    }

    pub fn persist_inboxes(&self) {
        let Ok(sessions) = self.sessions.lock() else { return };
        let map: serde_json::Map<String, serde_json::Value> = sessions
            .iter()
            .filter_map(|(sid, s)| {
                let inbox = s.inbox.lock().ok()?;
                (!inbox.is_empty()).then(|| (sid.clone(), serde_json::json!(*inbox)))
            })
            .collect();
        if let Ok(body) = serde_json::to_string_pretty(&map) {
            let _ = std::fs::write(self.inbox_file(), body);
        }
    }

    fn restore_inboxes(&self) {
        let Ok(text) = std::fs::read_to_string(self.inbox_file()) else { return };
        let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) else { return };
        let Ok(sessions) = self.sessions.lock() else { return };
        for (sid, rows) in map {
            let Some(session) = sessions.get(&sid) else { continue };
            if let Ok(items) = serde_json::from_value::<Vec<QueuedPrompt>>(rows)
                && let Ok(mut inbox) = session.inbox.lock()
            {
                *inbox = items;
            }
        }
    }

    /// Wires one child's stdout into the registry's event loop.
    fn wire_events(self: &Arc<Self>, sid: &str, pi: &PiRpc) {
        let (tx, mut rx) = mpsc::unbounded_channel::<PiEvent>();
        pi.set_events(tx);
        let reg = self.clone();
        let sid = sid.to_owned();
        // Learn the pi session file once the child is up, so the registry can restore it.
        let path_pi = pi.clone();
        let path_reg = self.clone();
        let path_sid = sid.clone();
        tokio::spawn(async move {
            let state = path_pi.request(serde_json::json!({ "type": "get_state" })).await;
            match state {
                Ok(state) => {
                    let session_id = state.data.get("sessionId").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                    // pi creates the file lazily; poll briefly for it to appear.
                    let mut path = None;
                    for _ in 0..15 {
                        path = find_session_file(&path_reg.session_dir, &session_id);
                        if path.is_some() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                    eprintln!(
                        "pi-bridge: session {path_sid} pi sessionId={session_id} file={}",
                        path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into())
                    );
                    if let (Some(path), Some(session)) = (path, path_reg.session(&path_sid))
                        // Cold-restored sessions already know their file (and a switch may be
                        // in flight); only fill the blank, never overwrite.
                        && session.pi_session_path().is_none()
                    {
                        session.set_pi(path_pi.clone(), Some(path));
                        path_reg.persist();
                    }
                }
                Err(e) => eprintln!("pi-bridge: session {path_sid} get_state failed: {e}"),
            }
        });
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    PiEvent::Event(record) => reg.on_pi_event(&sid, record),
                    PiEvent::Exited(code) => {
                        eprintln!("pi-bridge: session {sid} pi exited ({code:?})");
                        // A cold session stays in the registry; only a live child is lost.
                        if let Some(session) = reg.session(&sid) {
                            session.mark_dead();
                        }
                        reg.hub.publish("session.execution.failed", serde_json::json!({
                            "sessionID": sid,
                            "error": { "message": "the pi agent exited" },
                            "eventID": format!("evt_{}", Uuid::new_v4().simple()),
                        }));
                        break;
                    }
                    PiEvent::Broken(e) => eprintln!("pi-bridge: session {sid} pi stream broken: {e}"),
                }
            }
        });
    }

    /// One pi event → OpenCode SSE records + mirror updates.
    fn on_pi_event(self: &Arc<Self>, sid: &str, record: serde_json::Value) {
        let ty = record.get("type").and_then(|t| t.as_str()).unwrap_or("").to_owned();
        match ty.as_str() {
            "message_start" | "message_end" => self.on_message_boundary(sid, ty.as_str(), &record),
            "message_update" => self.on_message_update(sid, &record),
            "tool_execution_start" => self.on_tool_start(sid, &record),
            "tool_execution_update" => self.on_tool_update(sid, &record),
            "tool_execution_end" => self.on_tool_end(sid, &record),
            "turn_end" => self.on_turn_end(sid, &record),
            "agent_start" => {
                if let Some(session) = self.session(sid)
                    && let Ok(mut inner) = session.inner.lock()
                {
                    inner.running = true;
                }
            }
            "agent_settled" => self.on_agent_settled(sid, &record),
            "compaction_start" | "compaction_delta" | "compaction_end" => {
                self.on_pi_compaction(sid, ty.as_str(), &record)
            }
            "extension_ui_request" => self.on_extension_ui(sid, &record),
            _ => {}
        }
    }

    fn publish(&self, sid: &str, ty: &str, mut data: serde_json::Value) {
        if let Some(obj) = data.as_object_mut() {
            obj.insert("sessionID".into(), serde_json::Value::String(sid.to_owned()));
        }
        if let Some(session) = self.session(sid) {
            session.updated_ms.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        }
        self.hub.publish(ty, data);
    }

    fn on_message_boundary(self: &Arc<Self>, sid: &str, boundary: &str, record: &serde_json::Value) {
        let Some(message) = record.get("message") else { return };
        let role = message.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let Some(session) = self.session(sid) else { return };

        if boundary == "message_end" && role == "user" {
            // The desktop bubble is emitted when the prompt is accepted (see `submit_prompt`);
            // pi's echo carries no id, so it is ignored here.
            return;
        }
        if role != "assistant" {
            return;
        }

        if boundary == "message_start" {
            let mid = message_id_at(now_ms());
            let provider = message.get("provider").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let model = message.get("model").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            {
                let Ok(mut inner) = session.inner.lock() else { return };
                inner.live_assistant = Some(mid.clone());
                inner.blocks.clear();
                inner.step_error = None;
                inner.usage = None;
                if !provider.is_empty() && !model.is_empty() {
                    inner.model = Some((provider.clone(), model.clone()));
                }
            }
            if !provider.is_empty() && !model.is_empty() {
                session.set_model(&provider, &model);
            }
            let mut data = serde_json::json!({ "assistantMessageID": mid });
            if !provider.is_empty() && !model.is_empty() {
                data["model"] = serde_json::json!({ "providerID": provider, "id": model });
            }
            self.publish(sid, "session.step.started", data);
        } else {
            // message_end: finalize each tracked block's text (the reducer keeps live-streamed
            // text over shorter page copies, and `*.ended` carries the authoritative full text).
            let (mid, blocks) = {
                let Ok(inner) = session.inner.lock() else { return };
                (inner.live_assistant.clone(), inner.blocks.clone())
            };
            let Some(mid) = mid else { return };
            let mut text_ordinal = 0usize;
            let mut reasoning_ordinal = 0usize;
            for (kind, text, _block_start) in &blocks {
                let (ty, ordinal) = if kind == "text" {
                    ("session.text.ended".to_string(), text_ordinal)
                } else {
                    ("session.reasoning.ended".to_string(), reasoning_ordinal)
                };
                if kind == "text" {
                    text_ordinal += 1;
                } else {
                    reasoning_ordinal += 1;
                }
                self.publish(sid, &ty, serde_json::json!({
                    "assistantMessageID": mid,
                    "ordinal": ordinal,
                    "text": text,
                }));
            }
            // The message_end record carries the FINAL usage (message_update snapshots run at
            // zero until the provider reports); prefer it for the step's tokens.
            if let Some(usage) = message.get("usage").filter(|u| u.is_object() && u.get("totalTokens").and_then(|t| t.as_u64()).unwrap_or(0) > 0)
                && let Ok(mut inner) = session.inner.lock()
            {
                inner.usage = Some(usage.clone());
            }

            // An errored step must surface as `session.step.failed`, not a silently-empty reply.
            if message.get("stopReason").and_then(|v| v.as_str()) == Some("error")
                && let Some(error) = message.get("errorMessage").and_then(|v| v.as_str())
                && let Ok(mut inner) = session.inner.lock()
            {
                inner.step_error = Some(error.to_owned());
            }

            // Register the message's tool calls as owners of their upcoming executions.
            if let Some(content) = message.get("content").and_then(|c| c.as_array())
                && let Ok(mut inner) = session.inner.lock()
            {
                for block in content {
                    if block.get("type").and_then(|t| t.as_str()) == Some("toolCall")
                        && let (Some(call_id), Some(mid_slot)) = (block.get("id").and_then(|i| i.as_str()), inner.live_assistant.clone())
                    {
                        inner.tool_owner.insert(call_id.to_owned(), mid_slot);
                    }
                }
            }
        }
    }

    fn on_message_update(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let Some(event) = record.get("assistantMessageEvent") else { return };
        let Some(kind) = event.get("type").and_then(|t| t.as_str()) else { return };
        let Some(session) = self.session(sid) else { return };
        let Some(mid) = session.inner.lock().ok().and_then(|inner| inner.live_assistant.clone()) else { return };

        let is_text = kind == "text_delta";
        let is_thinking = kind == "thinking_delta";
        if !is_text && !is_thinking {
            return;
        }
        let Some(delta) = event.get("delta").and_then(|d| d.as_str()) else { return };
        let content_index = event.get("contentIndex").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
        // The record carries the live usage snapshot; keep the latest for step end.
        if let Some(usage) = record.get("usage").filter(|u| u.is_object()).cloned()
            && let Ok(mut inner) = session.inner.lock()
        {
            inner.usage = Some(usage.clone());
        }

        let (ordinal, is_new) = {
            let Ok(mut inner) = session.inner.lock() else { return };
            let kind_name = if is_text { "text" } else { "reasoning" };
            // Map the block index to its per-kind ordinal from the block table.
            let mut seen: usize = 0;
            let mut ordinal_for_index: Option<usize> = None;
            for (idx, (block_kind, _, _)) in inner.blocks.iter().enumerate() {
                if block_kind == kind_name {
                    if idx == content_index {
                        ordinal_for_index = Some(seen);
                    }
                    seen += 1;
                }
            }
            let _ = content_index;
            match ordinal_for_index {
                Some(o) => (o, false),
                None => {
                    // A block we have not seen: pi emits blocks in index order, so append.
                    let o = inner.blocks.iter().filter(|(k, _, _)| k == kind_name).count();
                    inner.blocks.push((kind_name.to_owned(), String::new(), now_ms()));
                    (o, true)
                }
            }
        };

        if is_new {
            let ty = if is_text { "session.text.started" } else { "session.reasoning.started" };
            self.publish(sid, ty, serde_json::json!({ "assistantMessageID": mid, "ordinal": ordinal }));
        }
        // Accumulate for the mirror.
        {
            let Ok(mut inner) = session.inner.lock() else { return };
            if let Some(slot) = inner.blocks.get_mut(content_index) {
                slot.1.push_str(delta);
            }
        }
        let ty = if is_text { "session.text.delta" } else { "session.reasoning.delta" };
        self.publish(sid, ty, serde_json::json!({
            "assistantMessageID": mid,
            "ordinal": ordinal,
            "delta": delta,
        }));
    }

    fn on_tool_start(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let Some(session) = self.session(sid) else { return };
        let call_id = record.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let name = record.get("toolName").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let args = record.get("args").cloned().unwrap_or(serde_json::json!({}));
        let mid = session.inner.lock().ok().and_then(|inner| {
            inner.tool_owner.get(&call_id).cloned().or_else(|| inner.live_assistant.clone())
        });
        let Some(mid) = mid else { return };
        let part = serde_json::json!({
            "type": "tool",
            "id": call_id,
            "name": name,
            "state": { "status": "running", "input": args.clone(), "metadata": {} },
        });
        if name == "subagent"
            && let Ok(mut inner) = session.inner.lock()
        {
            inner.subagent_calls.entry(call_id.clone()).or_default();
        }
        if let Ok(mut mirror) = session.mirror.lock() {
            mirror.tool_parts.push((Some(part), mid.clone()));
        }
        self.publish(sid, "session.tool.called", serde_json::json!({
            "assistantMessageID": mid, "id": call_id, "name": name, "input": args,
        }));
    }

    fn on_tool_update(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let Some(session) = self.session(sid) else { return };
        let Some(call_id) = record.get("toolCallId").and_then(|v| v.as_str()) else { return };
        let mid = session.inner.lock().ok().and_then(|inner| {
            inner.tool_owner.get(call_id).cloned().or_else(|| inner.live_assistant.clone())
        });
        let Some(mid) = mid else { return };
        let tracked = session.inner.lock().ok().is_some_and(|inner| inner.subagent_calls.contains_key(call_id));
        let output = text_of(record.get("partialResult"));
        // The live tool part's metadata comes from these events (the mirror only serves
        // refetches), so the first virtual child is linked here too.
        let session_link = tracked
            .then(|| {
                record
                    .pointer("/partialResult/details")
                    .map(crate::subagents::rows_from_details)
                    .and_then(|rows| rows.first().map(|r| crate::subagents::virtual_id(sid, call_id, &r.key)))
            })
            .flatten();
        let metadata = match &session_link {
            Some(vid) => serde_json::json!({ "output": output, "sessionID": vid }),
            None => serde_json::json!({ "output": output }),
        };
        self.publish(sid, "session.tool.progress", serde_json::json!({
            "assistantMessageID": mid, "id": call_id, "metadata": metadata,
        }));
        if tracked
            && let Some(details) = record.pointer("/partialResult/details")
        {
            self.sync_subagent_children(sid, call_id, details);
        }
    }

    fn on_tool_end(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let Some(session) = self.session(sid) else { return };
        let Some(call_id) = record.get("toolCallId").and_then(|v| v.as_str()) else { return };
        let is_error = record.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
        let tracked = session.inner.lock().ok().is_some_and(|inner| inner.subagent_calls.contains_key(call_id));
        let (mid, metadata, content) = {
            let output = text_of(record.get("result"));
            let content = content_of(record.get("result"));
            let mid = session.inner.lock().ok().and_then(|inner| {
                inner.tool_owner.get(call_id).cloned().or_else(|| inner.live_assistant.clone())
            });
            let metadata = if tracked {
                let link = record
                    .pointer("/result/details")
                    .map(crate::subagents::rows_from_details)
                    .and_then(|rows| rows.first().map(|r| crate::subagents::virtual_id(sid, call_id, &r.key)));
                match link {
                    Some(vid) => serde_json::json!({ "output": output, "sessionID": vid }),
                    None => serde_json::json!({ "output": output }),
                }
            } else {
                serde_json::json!({ "output": output })
            };
            (mid, metadata, content)
        };
        let Some(mid) = mid else { return };
        if let Ok(mut mirror) = session.mirror.lock() {
            for (part, _owner) in mirror.tool_parts.iter_mut().rev() {
                if let Some(p) = part
                    && p.get("id").and_then(|i| i.as_str()) == Some(call_id)
                {
                    let status = if is_error { "error" } else { "completed" };
                    p["state"]["status"] = serde_json::Value::String(status.into());
                    p["state"]["metadata"] = metadata.clone();
                    // `state.content` is where the desktop reads image attachments
                    // (`parse_attachments`) and the output text (`keep_tool_output`).
                    p["state"]["content"] = content.clone();
                    if is_error {
                        p["state"]["error"] = metadata.clone();
                    }
                }
            }
        }
        let (ty, mut data) = if is_error {
            ("session.tool.failed", serde_json::json!({ "id": call_id, "error": metadata, "content": content }))
        } else {
            ("session.tool.success", serde_json::json!({ "id": call_id, "metadata": metadata, "content": content }))
        };
        data["assistantMessageID"] = serde_json::Value::String(mid);
        self.publish(sid, ty, data);
        if tracked {
            let null = serde_json::Value::Null;
            self.finish_subagent_call(sid, call_id, record.get("result").unwrap_or(&null), is_error);
        }
    }

    fn on_turn_end(self: &Arc<Self>, sid: &str, _record: &serde_json::Value) {
        let Some(session) = self.session(sid) else { return };
        let (mid, error, usage) = {
            let Ok(inner) = session.inner.lock() else { return };
            (inner.live_assistant.clone(), inner.step_error.clone(), inner.usage.clone())
        };
        let Some(mid) = mid else { return };
        let failed = error.is_some();
        let json = {
            let Ok(inner) = session.inner.lock() else { return };
            session.assistant_json(&inner, &mid, true)
        };
        if let Ok(mut mirror) = session.mirror.lock() {
            mirror.messages.push(json);
        }
        let mut data = serde_json::json!({ "assistantMessageID": mid.clone() });
        if let Some(usage) = &usage {
            data["tokens"] = opencode_tokens(usage);
            data["cost"] = usage.pointer("/cost/total").cloned().unwrap_or(serde_json::json!(0.0));
        }
        if let Ok(mut inner) = session.inner.lock() {
            inner.live_assistant = None;
            inner.blocks.clear();
        }
        self.persist_mirror(sid);
        let ty = if failed { "session.step.failed" } else { "session.step.ended" };
        if failed {
            data["error"] = serde_json::json!({ "message": error.clone().unwrap_or_default() });
        }
        self.publish(sid, ty, data);

        // Accumulate the step's cost and push the session total (`session.usage.updated` —
        // the desktop's context panel reads `SessionInfo.cost`, updated live by this event).
        if let Some(step_cost) = usage.as_ref().and_then(|u| u.pointer("/cost/total")).and_then(|v| v.as_f64())
            && step_cost > 0.0
        {
            let total = {
                let Ok(mut cost) = session.cost.lock() else { return };
                *cost += step_cost;
                *cost
            };
            self.hub.publish(
                "session.usage.updated",
                serde_json::json!({ "sessionID": sid, "cost": total }),
            );
        }
    }

    /// Reconciles the session's cost against pi's own accounting (`get_session_stats`): pi's
    /// total includes assistant steps, tool-reported usage, compaction and — since pi 1.8 —
    /// usage extensions record via `pi.appendUsage()` (subagents), which step events alone miss.
    fn refresh_cost(self: &Arc<Self>, sid: &str) {
        let Some(session) = self.session(sid) else { return };
        if session.meta.lock().map(|m| m.parent.is_some()).unwrap_or(false) {
            return; // virtual children have no child to ask
        }
        let Some(pi) = session.pi() else { return };
        let reg = self.clone();
        let sid = sid.to_owned();
        tokio::spawn(async move {
            let Ok(resp) = pi.request(serde_json::json!({ "type": "get_session_stats" })).await else {
                return;
            };
            if !resp.success {
                return;
            }
            let Some(total) = resp.data.get("cost").and_then(|c| c.as_f64()) else {
                return;
            };
            let changed = session
                .cost
                .lock()
                .ok()
                .map(|mut cost| {
                    let changed = (*cost - total).abs() > 1e-9;
                    *cost = total;
                    changed
                })
                .unwrap_or(false);
            if changed {
                reg.hub.publish(
                    "session.usage.updated",
                    serde_json::json!({ "sessionID": sid, "cost": total }),
                );
            }
        });
    }

    fn on_agent_settled(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let aborted = record.get("aborted").and_then(|v| v.as_bool()).unwrap_or(false);
        let failed = self
            .session(sid)
            .and_then(|s| {
                s.inner.lock().ok().map(|mut inner| {
                    inner.running = false;
                    inner.step_error.is_some()
                })
            })
            .unwrap_or(false);
        // A turn that ended on its own drains the parked queue one prompt at a time; an
        // aborted one leaves it parked (Desktop's stop: "queued prompts stay parked").
        if !aborted {
            self.deliver_next_queued(sid);
        }
        let (ty, reason) = if aborted {
            ("session.execution.interrupted", serde_json::Value::String("aborted".into()))
        } else if failed {
            ("session.execution.failed", serde_json::Value::String("error".into()))
        } else {
            ("session.execution.succeeded", serde_json::Value::Null)
        };
        let event_id = format!("evt_{}", Uuid::new_v4().simple());
        // `sessionID` is required: the desktop attributes the event by `data.sessionID`
        // (`events/mod.rs:355`) — without it the session never leaves its running set.
        let mut data = serde_json::json!({ "eventID": event_id, "sessionID": sid });
        if !reason.is_null() {
            data["reason"] = reason;
        }
        // Top-level `id` too (`event_line` copies it to `executionEventID` for dedup).
        self.hub.publish_with_id(ty, data, event_id);
        // Snap the session cost to pi's own total (includes tool/compaction/appendUsage usage).
        self.refresh_cost(sid);
    }

    /// pi `compaction_*` → opencode `session.compaction.*`（reducer: started 建 Running、
    /// delta 追加 summary、end/failed 落定；失败/中止都翻译为 `.failed`）。
    fn on_pi_compaction(self: &Arc<Self>, sid: &str, pi_ty: &str, record: &serde_json::Value) {
        let reason = record.get("reason").and_then(|v| v.as_str()).unwrap_or("manual").to_owned();
        let evt_suffix = Uuid::new_v4().simple().to_string();
        match pi_ty {
            "compaction_start" => {
                let evt_id = format!("evt_{evt_suffix}");
                let msg_id = message_id_at(now_ms());
                if let Some(session) = self.session(sid)
                    && let Ok(mut inner) = session.inner.lock()
                {
                    inner.compaction = Some((evt_id.clone(), msg_id));
                }
                let event_id = evt_id.clone();
                self.hub.publish_with_id(
                    "session.compaction.started",
                    serde_json::json!({ "sessionID": sid, "reason": reason }),
                    event_id,
                );
            }
            "compaction_delta" => {
                let text = record
                    .get("delta")
                    .or_else(|| record.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.hub.publish(
                    "session.compaction.delta",
                    serde_json::json!({ "sessionID": sid, "text": text }),
                );
            }
            "compaction_end" => {
                let aborted = record.get("aborted").and_then(|v| v.as_bool()).unwrap_or(false);
                let error_message = record.get("errorMessage").and_then(|v| v.as_str());
                let result = record.get("result");
                // The compaction the desktop holds, from our start's ids.
                let msg_compaction = self.session(sid).and_then(|s| {
                    s.inner.lock().ok().and_then(|inner| inner.compaction.clone())
                });
                let (evt_id, msg_id) = msg_compaction
                    .unwrap_or_else(|| (format!("evt_{evt_suffix}"), message_id_at(now_ms())));

                let (ty, data) = if aborted {
                    (
                        "session.compaction.failed",
                        serde_json::json!({
                            "sessionID": sid,
                            "reason": reason,
                            "error": { "type": "aborted", "message": "compaction 已中止" },
                        }),
                    )
                } else if let Some(message) = error_message {
                    (
                        "session.compaction.failed",
                        serde_json::json!({
                            "sessionID": sid,
                            "reason": reason,
                            "error": { "type": "error", "message": message },
                        }),
                    )
                } else {
                    let summary = result
                        .and_then(|r| r.get("summary"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let usage = result.and_then(|r| r.get("usage")).cloned();
                    (
                        "session.compaction.ended",
                        serde_json::json!({
                            "sessionID": sid,
                            "reason": reason,
                            "text": summary,
                            "tokens": usage.as_ref().map(crate::session::opencode_tokens_pub).unwrap_or(serde_json::Value::Null),
                        }),
                    )
                };

                // 镜像：页面读取需要的 compaction 消息（parse_message "compaction" 形状）。
                let is_failed = ty == "session.compaction.failed";
                if let Some(session) = self.session(sid)
                    && let Ok(mut mirror) = session.mirror.lock()
                {
                    let mut m = serde_json::json!({
                        "id": msg_id,
                        "type": "compaction",
                        "status": if is_failed { "failed" } else { "completed" },
                        "reason": reason,
                        "summary": data.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                        "time": { "created": now_ms() },
                    });
                    if let Some(tokens) = data.get("tokens").filter(|t| t.is_object()) {
                        m["tokens"] = tokens.clone();
                    }
                    if let Some(error) = data.get("error").filter(|e| e.is_object()) {
                        m["error"] = error.clone();
                    }
                    mirror.messages.push(m);
                    if let Ok(mut inner) = session.inner.lock() {
                        inner.compaction = None;
                    }
                }

                self.hub.publish_with_id(ty, data, evt_id);
                if !is_failed {
                    // The summary call's own cost just landed in pi's stats; snap the total.
                    self.refresh_cost(sid);
                }
            }
            _ => {}
        }
    }

    /// pi `extension_ui_request`: dialog methods (select/confirm/input/editor) become desktop
    /// forms; pi blocks until the bridge answers with `extension_ui_response`. Fire-and-forget
    /// methods (notify/setStatus/setWidget/…) are ignored for now.
    fn on_extension_ui(self: &Arc<Self>, sid: &str, record: &serde_json::Value) {
        let method = record.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if !matches!(method, "select" | "confirm" | "input" | "editor") {
            return;
        }
        let Some((form_id, form)) = self.forms.create(sid, record) else { return };
        // A pi-side timeout auto-resolves the dialog; expire the desktop form at the same
        // moment so a late answer is never sent to a request pi already forgot.
        if let Some(timeout_ms) = record.get("timeout").and_then(|t| t.as_u64()) {
            let hub = self.forms.clone();
            let reg = self.clone();
            let fid = form_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
                if let Some((session, _response)) = hub.cancel(&fid) {
                    reg.hub.publish("form.cancelled", serde_json::json!({ "sessionID": session, "id": fid }));
                }
            });
        }
        self.hub.publish("form.created", form);
    }

    pub fn session(&self, sid: &str) -> Option<Arc<Session>> {
        self.sessions.lock().ok()?.get(sid).cloned()
    }

    /// Removes a session, kills its pi child and deletes the pi session file
    /// (`DELETE /api/session/{id}` — opencode semantics: deleting removes the stored session).
    pub fn remove_session(&self, sid: &str) -> Result<(), String> {
        let (session, children) = {
            let mut sessions = self.sessions.lock().map_err(|_| "registry poisoned")?;
            let session = sessions.remove(sid);
            // Deleting a parent takes its virtual subagent sessions with it (the desktop
            // cascades the same way, `incoming.rs apply_deleted`).
            let children: Vec<String> = sessions
                .values()
                .filter_map(|s| {
                    let meta = s.meta.lock().ok()?;
                    (meta.parent.as_deref() == Some(sid)).then(|| meta.id.clone())
                })
                .collect();
            for vid in &children {
                sessions.remove(vid);
            }
            (session, children)
        };
        for vid in &children {
            let _ = std::fs::remove_file(self.virtual_transcript_file(vid));
        }
        match session {
            Some(session) => {
                if let Some(path) = session.pi_session_path() {
                    let _ = std::fs::remove_file(&path);
                }
                let _ = std::fs::remove_file(self.virtual_transcript_file(sid));
                let _ = std::fs::remove_file(self.mirror_file(sid));
                session.shutdown();
                self.persist();
                self.persist_inboxes();
                Ok(())
            }
            // Idempotent: a second DELETE for an already-gone session succeeds, so the
            // desktop's retry/toast never reports a failure for work that was done.
            None => Ok(()),
        }
    }

    /// All sessions, newest first.
    pub fn list(&self) -> Vec<SessionMeta> {
        let Ok(sessions) = self.sessions.lock() else { return Vec::new() };
        let mut metas: Vec<SessionMeta> = sessions
            .values()
            .filter_map(|s| s.meta.lock().ok().map(|m| m.clone()))
            .collect();
        metas.sort_by_key(|m| std::cmp::Reverse(m.created_ms));
        metas
    }
}

/// Minted ids shared with the API layer.
pub fn new_id_pub(prefix: &str) -> String {
    new_id(prefix)
}

/// A message id as opencode makes them (`Identifier.ascending`, opencode-kit `client/ids.rs`):
/// `msg_` + 12 hex digits of `ms * 0x1000 + counter` + 14 random base62 chars. They sort
/// lexicographically by time — the desktop's transcript merge INSERTS BY ID ORDER
/// (`partition_point(|o| o.id() < m.id())`, `transcript.rs`), so the old random-uuid ids made
/// new messages sort before old cached ones: the "reopened and the tail is stuck" bug.
pub fn message_id_at(ms: i64) -> String {
    use std::sync::Mutex as StdMutex;
    static LAST: StdMutex<(u64, u64)> = StdMutex::new((0, 0));
    let ms = ms.max(0) as u64;
    let counter = {
        let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.0 != ms {
            *last = (ms, 0);
        }
        last.1 += 1;
        last.1
    };
    let value = ms.wrapping_mul(0x1000).wrapping_add(counter) & 0xffff_ffff_ffff;
    format!("msg_{value:012x}{}", random_base62(14))
}

/// The same shape but deterministic in `seed`: a rebuilt transcript must reproduce the SAME id
/// for the same source message across bridge restarts (the desktop dedupes by id).
pub fn stable_message_id(ms: i64, seed: &str) -> String {
    let ms = ms.max(0) as u64;
    let value = ms.wrapping_mul(0x1000) & 0xffff_ffff_ffff;
    // 14 base62 chars from a stable hash of the seed (FNV-1a, rehashed per char).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = format!("msg_{value:012x}");
    let mut r = h;
    for _ in 0..14 {
        out.push(CHARS[(r % 62) as usize] as char);
        r = r / 62 + 1; // +1 keeps the stream moving when r hits 0
    }
    out
}

fn random_base62(n: usize) -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(n);
    for b in Uuid::new_v4().as_bytes().iter().cycle().take(n) {
        out.push(CHARS[(*b as usize) % 62] as char);
    }
    out
}

pub fn now_ms_pub() -> i64 {
    now_ms()
}

/// The pi→opencode usage normalization, shared with the compaction translation.
pub fn opencode_tokens_pub(usage: &serde_json::Value) -> serde_json::Value {
    opencode_tokens(usage)
}

impl Session {
    /// Stages a revert at `messageID` (the desktop hides messages after it).
    pub fn stage_revert(&self, message_id: &str) {
        if let Ok(mut meta) = self.meta.lock() {
            meta.revert_point = Some(message_id.to_owned());
        }
    }

    /// Clears a staged revert (`DELETE /revert`): nothing was deleted, the desktop just
    /// shows everything again.
    pub fn clear_revert(&self) {
        if let Ok(mut meta) = self.meta.lock() {
            meta.revert_point = None;
        }
    }

    pub fn revert_point(&self) -> Option<String> {
        self.meta.lock().ok().and_then(|m| m.revert_point.clone())
    }

    /// Commits the staged revert: kills the live child, truncates the pi session file and the
    /// mirror to just before `message_id`, then reports the new tail via
    /// `session.revert.committed {to}` (the desktop truncates its own transcript on it).
    /// `message_id` is the desktop-visible id; entries whose ids embed a pi entry id
    /// (`msg_<entryid>`, restored transcripts) truncate the file precisely, live-minted ids
    /// fall back to dropping the file tail from the matching role's last entry.
    pub fn commit_revert(&self, message_id: &str) -> Result<(), String> {
        self.shutdown(); // a live child would keep writing the entries we are removing
        let Some(src) = self.pi_session_path() else {
            return Err("该会话还没有 pi 会话文件".into());
        };
        let text = std::fs::read_to_string(&src).map_err(|e| format!("read {}: {e}", src.display()))?;

        // Locate `message_id` in the mirror for the role fallback.
        let role = {
            let Ok(mirror) = self.mirror.lock() else { return Err("mirror poisoned".into()) };
            mirror
                .messages
                .iter()
                .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(message_id))
                .map(|m| m.get("type").and_then(|t| t.as_str()).unwrap_or("").to_owned())
        };

        let mut kept: Vec<&str> = Vec::new();
        let mut cut = false;
        if let Some(entry_id) = message_id.strip_prefix("msg_") {
            // Precise: keep everything not in the boundary entry's descendant set. Ancestors
            // first — walk parent links from every entry; entries whose chain does NOT pass
            // through the boundary (i.e. boundary itself and its descendants) are dropped.
            let mut parents: HashMap<String, String> = HashMap::new();
            let mut lines_by_id: HashMap<String, &str> = HashMap::new();
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                    && let Some(id) = v.get("id").and_then(|x| x.as_str())
                {
                    if let Some(parent) = v.get("parentId").and_then(|x| x.as_str()) {
                        parents.insert(id.to_owned(), parent.to_owned());
                    }
                    if id == entry_id {
                        cut = true;
                    } else {
                        lines_by_id.insert(id.to_owned(), line);
                    }
                }
            }
            if !cut {
                return Err(format!("message {message_id} not found in the pi session file"));
            }
            // Ancestor chain of the boundary (excluding it).
            let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut cursor = parents.get(entry_id).cloned();
            while let Some(id) = cursor {
                keep.insert(id.clone());
                cursor = parents.get(&id).cloned();
            }
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                    && let Some(id) = v.get("id").and_then(|x| x.as_str())
                    && (v.get("type").and_then(|t| t.as_str()) == Some("session") || keep.contains(id)) {
                        kept.push(line);
                    }
            }
            let _ = lines_by_id;
        } else {
            // Live-minted id: drop the file tail from the last entry of the same role.
            let want_role = role.as_deref().unwrap_or("user");
            let mut last_idx: Option<usize> = None;
            for (i, line) in text.lines().enumerate() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                    && v.get("type").and_then(|t| t.as_str()) == Some("message")
                    && let Some(m) = v.get("message")
                    && m.get("role").and_then(|r| r.as_str()) == Some(want_role)
                {
                    last_idx = Some(i);
                }
            }
            let Some(last_idx) = last_idx else {
                return Err(format!("message {message_id} not found in the pi session file"));
            };
            for (i, line) in text.lines().enumerate() {
                if i < last_idx {
                    kept.push(line);
                } else {
                    cut = true;
                }
            }
        }
        if !cut {
            return Err(format!("message {message_id} not found in the pi session file"));
        }

        // Backup, then replace the pi session file.
        let backup = src.with_extension("jsonl.revert-bak");
        std::fs::copy(&src, &backup).map_err(|e| format!("backup {}: {e}", src.display()))?;
        std::fs::write(&src, kept.join("\n") + "\n").map_err(|e| format!("write {}: {e}", src.display()))?;

        // Rebuild the mirror from the truncated file.
        {
            let Ok(mut mirror) = self.mirror.lock() else { return Err("mirror poisoned".into()) };
            mirror.messages.clear();
            mirror.tool_parts.clear();
        }
        self.rebuild_mirror_from_pi_file(&src);
        if let Ok(mut meta) = self.meta.lock() {
            meta.revert_point = None;
        }
        let sid = self.meta.lock().ok().map(|m| m.id.clone());
        if let (Some(registry), Some(sid)) = (self.config_slot.lock().ok().and_then(|w| w.upgrade()), sid) {
            registry.persist_mirror(&sid);
        }
        Ok(())
    }

    /// Removes a dangling trailing user message (a prompt whose run never produced a reply —
    /// e.g. the bridge died mid-turn). `true` when one was taken back.
    pub fn take_back_dangling_prompt(&self) -> bool {
        let Ok(mut mirror) = self.mirror.lock() else { return false };
        if matches!(
            mirror.messages.last().map(|m| m.get("type").and_then(|t| t.as_str())),
            Some(Some("user"))
        ) {
            mirror.messages.pop();
            true
        } else {
            false
        }
    }

    /// First prompt names the session (Desktop shows it in the tab and menus).
    pub fn set_title_if_new(&self, text: &str) {
        let Ok(mut meta) = self.meta.lock() else { return };
        if meta.title != "New session" {
            return;
        }
        let mut title: String = text.trim().lines().next().unwrap_or("").chars().take(80).collect();
        if title.is_empty() {
            title = "New session".into();
        }
        meta.title = title;
    }

    pub fn created_ms(&self) -> i64 {
        self.meta.lock().map(|m| m.created_ms).unwrap_or(0)
    }

    /// Records the session's model (`…/model` switches, prompt-carried models, live steps).
    pub fn set_model(&self, provider: &str, id: &str) {
        if provider.is_empty() || id.is_empty() {
            return;
        }
        if let Ok(mut meta) = self.meta.lock() {
            meta.model = Some((provider.to_owned(), id.to_owned()));
        }
    }

    #[allow(dead_code)] // for the upcoming revert/compact work
    pub fn current_model(&self) -> Option<(String, String)> {
        self.meta.lock().ok().and_then(|m| m.model.clone())
    }

    /// The child died: go cold (a later prompt respawns onto the stored session file).
    fn mark_dead(&self) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.pi = None;
        }
    }

    /// Kills the pi child (registry eviction / DELETE rollback).
    pub fn shutdown(&self) {
        if let Ok(mut runtime) = self.runtime.lock()
            && let Some(pi) = runtime.pi.take()
        {
            pi.abort_child();
        }
    }

    /// Creates a forked session from this one (`POST …/fork`): copies the pi session file,
    /// keeping the ancestor chain of `before`'s pi entry (opencode forks BEFORE the message),
    /// or everything when `before` is None/unmappable. Returns (new session, new pi file).
    /// The fork starts cold; its first prompt respawns pi on the copied file.
    pub fn fork_from(
        &self,
        registry: &Arc<Registry>,
        wanted_id: &str,
        before_opencode_id: Option<&str>,
    ) -> Result<(Arc<Session>, PathBuf), String> {
        let src = self.pi_session_path().ok_or("该会话还没有 pi 会话文件（从未对话）")?;
        let before_entry = before_opencode_id.and_then(|id| id.strip_prefix("msg_").map(str::to_owned));

        let text = std::fs::read_to_string(&src).map_err(|e| format!("read {}: {e}", src.display()))?;

        // Split the session header (type=session, no parentId) from the entries: the header is
        // ALWAYS kept (pi rejects a file without it), and `before` truncation applies to the
        // entry tree only.
        let mut header_line: Option<&str> = None;
        let mut body: Vec<(&str, serde_json::Value)> = Vec::new();
        for line in text.lines() {
            let parsed = serde_json::from_str::<serde_json::Value>(line);
            if let Ok(v) = parsed {
                if v.get("type").and_then(|t| t.as_str()) == Some("session") && v.get("parentId").is_none() {
                    header_line = Some(line);
                } else {
                    body.push((line, v));
                }
            }
        }

        let mut out_lines: Vec<String> = Vec::new();
        if let Some(header) = header_line {
            out_lines.push(header.to_owned());
        }
        match before_entry {
            None => out_lines.extend(body.iter().map(|(line, _)| (*line).to_owned())),
            Some(entry_id) => {
                // id → (parentId, line); keep the ancestor chain of the boundary entry
                // (excluding the boundary itself — "fork BEFORE this message").
                let mut by_id: HashMap<String, (String, String)> = HashMap::new();
                for (line, v) in &body {
                    if let (Some(id), Some(parent)) = (
                        v.get("id").and_then(|x| x.as_str()).map(str::to_owned),
                        v.get("parentId").and_then(|x| x.as_str()).map(str::to_owned),
                    ) {
                        by_id.insert(id, (parent, (*line).to_owned()));
                    }
                }
                let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut cursor = by_id.get(&entry_id).map(|(parent, _)| parent.clone());
                while let Some(id) = cursor {
                    keep.insert(id.clone());
                    cursor = by_id.get(&id).map(|(parent, _)| parent.clone());
                }
                out_lines.extend(
                    body.iter()
                        .filter(|(_, v)| v.get("id").and_then(|x| x.as_str()).is_some_and(|id| keep.contains(id)))
                        .map(|(line, _)| (*line).to_owned()),
                );
            }
        }
        if out_lines.is_empty() {
            return Err("fork 截断后没有剩余内容".into());
        }
        // The header's session id must be unique: mint a new uuid for the copy.
        let new_pi_session_id = Uuid::new_v4();
        if let Some(first) = out_lines.first_mut()
            && let Ok(mut header) = serde_json::from_str::<serde_json::Value>(first)
            && header.get("type").and_then(|t| t.as_str()) == Some("session")
        {
            header["id"] = serde_json::Value::String(new_pi_session_id.to_string());
            *first = serde_json::to_string(&header).map_err(|e| e.to_string())?;
        }

        let dest = self.config.session_dir.join(format!(
            "{}_{}.jsonl",
            chrono_like_timestamp(),
            new_pi_session_id
        ));
        std::fs::write(&dest, out_lines.join("
") + "
").map_err(|e| format!("write {}: {e}", dest.display()))?;

        let parent_meta = self.meta.lock().map(|m| m.clone()).map_err(|_| "meta poisoned")?;
        let meta = SessionMeta {
            id: wanted_id.to_owned(),
            title: format!("{}（分支）", parent_meta.title),
            directory: parent_meta.directory.clone(),
            project_id: String::new(),
            agent: parent_meta.agent.clone(),
            created_ms: now_ms(),
            model: parent_meta.model.clone(),
            revert_point: None,
            parent: None,
        };
        let _ = &parent_meta;
        let session = Arc::new(Session::new(meta.clone(), self.config.clone(), None, Some(dest.clone())));
        session.set_registry(Arc::downgrade(registry));
        if let Some(path) = session.pi_session_path() {
            session.rebuild_mirror_from_pi_file(&path);
        }
        registry
            .sessions
            .lock()
            .map_err(|_| "registry poisoned")?
            .insert(meta.id.clone(), session.clone());
        registry.persist();
        Ok((session, dest))
    }

    /// Adopts pi's own fork (`RPC fork` → `get_state.sessionFile`): the live child already
    /// switched onto the new file, so the fork session takes it over (events wired, mirror
    /// rebuilt), while this session keeps its cold path for the next `ensure_live`.
    pub fn adopt_fork(
        self: &Arc<Self>,
        registry: &Arc<Registry>,
        wanted_id: &str,
        child: crate::pi_rpc::PiRpc,
        new_path: PathBuf,
    ) -> Result<Arc<Session>, String> {
        let parent_meta = self.meta.lock().map(|m| m.clone()).map_err(|_| "meta poisoned")?;
        let meta = SessionMeta {
            id: wanted_id.to_owned(),
            title: format!("{}（分支）", parent_meta.title),
            directory: parent_meta.directory.clone(),
            project_id: String::new(),
            agent: parent_meta.agent.clone(),
            created_ms: now_ms(),
            model: parent_meta.model.clone(),
            revert_point: None,
            parent: None,
        };
        let session = Arc::new(Session::new(meta.clone(), self.config.clone(), Some(child.clone()), Some(new_path.clone())));
        session.set_registry(Arc::downgrade(registry));
        session.rebuild_mirror_from_pi_file(&new_path);
        registry
            .sessions
            .lock()
            .map_err(|_| "registry poisoned")?
            .insert(meta.id.clone(), session.clone());
        registry.persist();
        registry.wire_events(&meta.id, &child);
        Ok(session)
    }

    /// Rebuilds the transcript mirror from the pi session JSONL (`session-format.md`): entries
    /// are a tree; our sessions are linear, so file order is branch order.
    pub fn rebuild_mirror_from_pi_file(&self, path: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(path) else { return false };
        let Ok(mut mirror) = self.mirror.lock() else { return false };
        let mut model: Option<(String, String)> = None;
        let mut tools: HashMap<String, usize> = HashMap::new(); // callId → assistant msg index
        let mut assistant_idx: Vec<usize> = Vec::new();
        let mut last_timestamp: i64 = 0;
        for line in text.lines() {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            match entry.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "model_change" => {
                    let provider = entry.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                    let id = entry.get("modelId").and_then(|v| v.as_str()).unwrap_or("");
                    if !provider.is_empty() && !id.is_empty() {
                        model = Some((provider.to_owned(), id.to_owned()));
                    }
                }
                "message" => {
                    let Some(message) = entry.get("message") else { continue };
                    let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
                    let entry_id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    // pi stamps ISO strings; parse them (else keep entries strictly ordered
                    // by nudging one millisecond past the previous entry).
                    let mut timestamp = entry.get("timestamp").and_then(iso_to_ms).unwrap_or(-1);
                    if timestamp <= last_timestamp {
                        timestamp = last_timestamp + 1;
                    }
                    last_timestamp = timestamp;
                    match role {
                        "user" => {
                            let text = message
                                .get("content")
                                .and_then(|c| c.as_array())
                                .map(|blocks| {
                                    blocks.iter().filter_map(|b| b.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("")
                                })
                                .unwrap_or_default();
                            // pi keeps sent images as ImageContent blocks in the session file;
                            // surface them as display attachments (`files`) or a reopened
                            // window shows a broken-image placeholder for that message.
                            let files: Vec<serde_json::Value> = message
                                .get("content")
                                .and_then(|c| c.as_array())
                                .map(|blocks| {
                                    blocks
                                        .iter()
                                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("image"))
                                        .filter_map(|b| {
                                            let data = b.get("data").and_then(|d| d.as_str())?;
                                            let mime = b.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png");
                                            let ext = mime.rsplit('/').next().unwrap_or("png");
                                            Some(serde_json::json!({ "type": "file", "mime": mime, "name": format!("image.{ext}"), "data": data }))
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            let mut user_message = serde_json::json!({
                                "id": stable_message_id(timestamp, entry_id),
                                "type": "user",
                                "text": text,
                                "time": { "created": timestamp },
                            });
                            if !files.is_empty() {
                                user_message["files"] = serde_json::Value::Array(files);
                            }
                            mirror.messages.push(user_message);
                        }
                        "assistant" => {
                            let mut content = Vec::new();
                            if let Some(blocks) = message.get("content").and_then(|c| c.as_array()) {
                                for block in blocks {
                                    match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                        "text" => content.push(serde_json::json!({ "type": "text", "text": block.get("text").and_then(|t| t.as_str()).unwrap_or("") })),
                                        "thinking" => content.push(serde_json::json!({
                                            "type": "reasoning",
                                            "text": block.get("text").and_then(|t| t.as_str()).unwrap_or(""),
                                            "time": { "created": timestamp, "completed": timestamp },
                                        })),
                                        "toolCall" => {
                                            let call_id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                            let part = serde_json::json!({
                                                "type": "tool",
                                                "id": call_id,
                                                "name": block.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                                "state": { "status": "running", "input": block.get("arguments").cloned().unwrap_or(serde_json::json!({})), "metadata": {} },
                                            });
                                            if !call_id.is_empty() {
                                                tools.insert(call_id.to_owned(), mirror.messages.len());
                                            }
                                            content.push(part);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            let error = if message.get("stopReason").and_then(|v| v.as_str()) == Some("error") {
                                serde_json::json!({ "message": message.get("errorMessage").and_then(|v| v.as_str()).unwrap_or("the step failed") })
                            } else {
                                serde_json::Value::Null
                            };
                            let usage = message.get("usage").filter(|u| u.is_object()).cloned().unwrap_or(serde_json::Value::Null);
                            let model_json = match &model {
                                Some((p, i)) => serde_json::json!({ "providerID": p, "id": i }),
                                None => serde_json::Value::Null,
                            };
                            mirror.messages.push(serde_json::json!({
                                "id": stable_message_id(timestamp, entry_id),
                                "type": "assistant",
                                "content": content,
                                "model": model_json,
                                "time": { "created": timestamp, "completed": timestamp },
                                "cost": usage.pointer("/cost/total").cloned().unwrap_or(serde_json::json!(0.0)),
                                "tokens": opencode_tokens(&usage),
                                "error": error,
                            }));
                            assistant_idx.push(mirror.messages.len() - 1);
                        }
                        "toolResult" => {
                            // Attach to the tool part of the assistant message that asked.
                            let call_id = message.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("");
                            let output = message
                                .get("content")
                                .and_then(|c| c.as_array())
                                .map(|blocks| {
                                    blocks.iter().filter_map(|b| b.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("\n")
                                })
                                .unwrap_or_default();
                            let is_error = message.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
                            if let Some(&msg_idx) = tools.get(call_id)
                                && let Some(assistant) = mirror.messages.get_mut(msg_idx)
                                && let Some(parts) = assistant.get_mut("content").and_then(|c| c.as_array_mut())
                            {
                                for part in parts.iter_mut() {
                                    if part.get("type").and_then(|t| t.as_str()) == Some("tool")
                                        && part.get("id").and_then(|i| i.as_str()) == Some(call_id)
                                    {
                                        part["state"]["status"] = serde_json::Value::String(if is_error { "error".into() } else { "completed".into() });
                                        part["state"]["metadata"] = serde_json::json!({ "output": output });
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        let _ = assistant_idx;
        if let Some((provider, id)) = model {
            self.set_model(&provider, &id);
        }
        // Restore the running cost total from the messages' costs.
        let total: f64 = mirror
            .messages
            .iter()
            .filter_map(|m| m.get("cost").and_then(|c| c.as_f64()))
            .sum();
        if let Ok(mut cost) = self.cost.lock() {
            *cost = total;
        }
        !mirror.messages.is_empty()
    }
}

/// `<session_dir>/*_<uuid>.jsonl` for a pi session id.
fn find_session_file(session_dir: &Path, session_id: &str) -> Option<PathBuf> {
    std::fs::read_dir(session_dir).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        name.ends_with(&format!("_{session_id}.jsonl")).then(|| entry.path())
    })
}

/// The desktop's tool-result `content` array from a pi result: text blocks pass through, and
/// pi's `{type:"image", data, mimeType}` blocks become `{type:"file", mime, name, data}` so
/// `parse_attachments` picks them up as image previews (the desktop filters non-"file" types).
fn content_of(value: Option<&serde_json::Value>) -> serde_json::Value {
    let Some(value) = value else { return serde_json::json!([]) };
    let Some(blocks) = value.get("content").and_then(|c| c.as_array()) else {
        return serde_json::json!([]);
    };
    let mut out = Vec::new();
    let mut image_n = 0;
    for block in blocks {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    out.push(serde_json::json!({ "type": "text", "text": text }));
                }
            }
            Some("image") => {
                let Some(data) = block.get("data").and_then(|d| d.as_str()) else { continue };
                let mime = block.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png");
                let ext = mime.rsplit('/').next().unwrap_or("png");
                image_n += 1;
                out.push(serde_json::json!({
                    "type": "file",
                    "mime": mime,
                    "name": format!("image-{image_n}.{ext}"),
                    "data": data,
                }));
            }
            _ => {}
        }
    }
    serde_json::Value::Array(out)
}

/// First text of a pi result/partial block list.
fn text_of(value: Option<&serde_json::Value>) -> String {
    let Some(value) = value else { return String::new() };
    let mut out = String::new();
    if let Some(content) = value.get("content").and_then(|c| c.as_array()) {
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) == Some("text")
                && let Some(text) = block.get("text").and_then(|t| t.as_str())
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
    }
    out
}

#[cfg(test)]
mod subagent_lifecycle_tests {
    //! The virtual-subagent pipeline end to end, without a pi child: synthetic
    //! `tool_execution_*` records drive the same handlers the event loop calls.
    use super::*;
    use crate::subagents::ChildState;

    fn test_registry() -> Arc<Registry> {
        let dir = std::env::temp_dir().join(format!("pi-bridge-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Registry::new(
            Hub::new(),
            "pi".into(),
            dir.clone(),
            dir,
            None,
            None,
            "http://127.0.0.1:1".into(),
            "token".into(),
            "read".into(),
        )
    }

    fn add_parent(reg: &Arc<Registry>, sid: &str) {
        let meta = SessionMeta {
            id: sid.into(),
            title: "parent".into(),
            directory: reg.cwd.display().to_string(),
            project_id: String::new(),
            agent: "build".into(),
            created_ms: now_ms(),
            model: None,
            revert_point: None,
            parent: None,
        };
        let session = Arc::new(Session::new(meta, reg.session_config(), None, None));
        session.set_registry(Arc::downgrade(reg));
        session.inner.lock().unwrap().live_assistant = Some("msg_live".into());
        reg.sessions.lock().unwrap().insert(sid.into(), session);
    }

    fn single_update(call: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "toolCallId": call,
            "partialResult": {
                "content": [{ "type": "text", "text": "working" }],
                "details": {
                    "mode": "single",
                    "progress": [{ "index": 0, "agent": "scout", "sessionName": "ping", "status": status,
                                   "recentOutput": ["…"], "toolCount": 1, "durationMs": 1500 }],
                    "results": [],
                },
            },
        })
    }

    #[test]
    fn subagent_call_creates_and_settles_virtual_child() {
        let reg = test_registry();
        add_parent(&reg, "ses_p");
        let call = "tool_abc";
        let vid = crate::subagents::virtual_id("ses_p", call, "0");

        reg.on_tool_start("ses_p", &serde_json::json!({ "toolCallId": call, "toolName": "subagent", "args": { "agent": "scout" } }));
        reg.on_tool_update("ses_p", &single_update(call, "running"));

        // The virtual child exists, points at its parent, and shows the running view.
        let child = reg.session(&vid).expect("virtual child session");
        assert_eq!(child.meta.lock().unwrap().parent.as_deref(), Some("ses_p"));
        {
            let mirror = child.mirror.lock().unwrap();
            assert_eq!(mirror.messages.len(), 1);
            assert!(mirror.messages[0]["id"].as_str().unwrap().ends_with("_live"));
        }
        // The parent's tool part links the child (`metadata.sessionID`).
        {
            let parent = reg.session("ses_p").unwrap();
            let mirror = parent.mirror.lock().unwrap();
            let part = mirror.tool_parts.iter().find_map(|(p, _)| p.clone()).expect("tool part");
            assert_eq!(part["state"]["metadata"]["sessionID"].as_str(), Some(vid.as_str()));
        }

        // Terminal update, then the tool ends with the child's full messages.
        reg.on_tool_update("ses_p", &single_update(call, "completed"));
        reg.on_tool_end("ses_p", &serde_json::json!({
            "toolCallId": call,
            "isError": false,
            "result": {
                "content": [{ "type": "text", "text": "PONG" }],
                "details": {
                    "mode": "single",
                    "progress": [{ "index": 0, "agent": "scout", "sessionName": "ping", "status": "completed" }],
                    "results": [{ "messages": [
                        { "role": "user", "content": [{ "type": "text", "text": "say PONG" }], "timestamp": 1 },
                        { "role": "assistant", "content": [{ "type": "text", "text": "PONG" }], "timestamp": 2 },
                    ]}],
                },
            },
        }));

        // Final transcript replaced the running view; tracking state is gone.
        {
            let mirror = child.mirror.lock().unwrap();
            assert_eq!(mirror.messages.len(), 2);
            assert_eq!(mirror.messages[1]["content"][0]["text"], "PONG");
        }
        assert!(reg.session("ses_p").unwrap().inner.lock().unwrap().subagent_calls.is_empty());
        // The transcript was persisted for restart recovery.
        assert!(reg.virtual_transcript_file(&vid).exists());
        // A virtual session refuses to spawn a pi child.
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert!(rt.block_on(child.ensure_live()).is_err());
        // Deleting the parent cascades the child away.
        reg.remove_session("ses_p").unwrap();
        assert!(reg.session(&vid).is_none());
        assert!(!reg.virtual_transcript_file(&vid).exists());
    }

    #[test]
    fn inbox_queues_and_drains_on_settle() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = rt.enter();
        let reg = test_registry();
        add_parent(&reg, "ses_q");
        let session = reg.session("ses_q").unwrap();

        // Busy: a queued prompt parks (no bubble yet).
        session.inner.lock().unwrap().running = true;
        reg.queue_prompt("ses_q", QueuedPrompt { id: "msg_q1".into(), text: "second".into(), model: None, images: Vec::new() });
        reg.queue_prompt("ses_q", QueuedPrompt { id: "msg_q2".into(), text: "third".into(), model: None, images: Vec::new() });
        assert_eq!(session.inbox.lock().unwrap().len(), 2);
        assert!(!session.mirror.lock().unwrap().messages.iter().any(|m| m["id"] == "msg_q1"));

        // Cancel one.
        assert!(reg.cancel_queued("ses_q", "msg_q2"));
        assert!(!reg.cancel_queued("ses_q", "msg_q2"));
        assert_eq!(session.inbox.lock().unwrap().len(), 1);

        // An aborted settle leaves the queue parked.
        reg.on_agent_settled("ses_q", &serde_json::json!({ "aborted": true }));
        assert_eq!(session.inbox.lock().unwrap().len(), 1);
        assert!(!session.is_running());

        // A natural settle delivers: item leaves, the bubble lands with the inbox id.
        session.inner.lock().unwrap().running = true;
        reg.on_agent_settled("ses_q", &serde_json::json!({ "aborted": false }));
        assert!(session.inbox.lock().unwrap().is_empty());
        assert!(session.mirror.lock().unwrap().messages.iter().any(|m| m["id"] == "msg_q1" && m["type"] == "user"));

        // The queue file persisted the drain.
        let text = std::fs::read_to_string(reg.inbox_file()).unwrap_or_default();
        assert!(!text.contains("msg_q1"));
    }

    #[test]
    fn workflow_children_each_get_a_session() {
        let reg = test_registry();
        add_parent(&reg, "ses_w");
        let call = "tool_wf";
        reg.on_tool_start("ses_w", &serde_json::json!({ "toolCallId": call, "toolName": "subagent", "args": {} }));
        reg.on_tool_update("ses_w", &serde_json::json!({
            "toolCallId": call,
            "partialResult": { "details": {
                "mode": "workflow",
                "runId": "wf-1",
                "workflowChildren": { "children": [
                    { "childId": "build", "state": "completed", "agent": "builder" },
                    { "childId": "test", "state": "running", "agent": "tester" },
                ]},
            }},
        }));
        let build = reg.session(&crate::subagents::virtual_id("ses_w", call, "build")).expect("build child");
        let test = reg.session(&crate::subagents::virtual_id("ses_w", call, "test")).expect("test child");
        assert_eq!(build.meta.lock().unwrap().parent.as_deref(), Some("ses_w"));
        assert_eq!(test.meta.lock().unwrap().parent.as_deref(), Some("ses_w"));
        let states = reg.session("ses_w").unwrap().inner.lock().unwrap().subagent_calls.get(call).cloned().unwrap();
        assert_eq!(states.len(), 2);
        assert!(states.iter().any(|(_, s)| *s == ChildState::Completed));
        assert!(states.iter().any(|(_, s)| *s == ChildState::Running));
    }
}

#[cfg(test)]
mod id_ordering_tests {
    //! The desktop merges transcripts by lexicographic id order (`transcript.rs`
    //! `partition_point(|o| o.id() < m.id())`): ids must sort by time or a reopened window
    //! files new messages before old cached ones (the "tail stuck at an old message" bug).
    use super::*;

    #[test]
    fn message_ids_sort_by_time() {
        let morning = message_id_at(1_796_100_000_000);
        let noon = message_id_at(1_796_140_000_000);
        let evening = message_id_at(1_796_200_000_000);
        assert!(morning < noon && noon < evening, "{morning} {noon} {evening}");
        // Same-millisecond mints stay strictly increasing (the counter).
        let a = message_id_at(1_796_300_000_000);
        let b = message_id_at(1_796_300_000_000);
        assert!(a < b);
        // The official shape: msg_ + 12 hex + 14 base62 (the 48-bit masked value, as upstream).
        assert_eq!(morning.len(), 4 + 12 + 14);
        assert!(morning[4..16].chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn stable_ids_reproduce_across_rebuilds() {
        let a = stable_message_id(1_796_140_000_000, "entry-abc");
        let b = stable_message_id(1_796_140_000_000, "entry-abc");
        let c = stable_message_id(1_796_140_000_000, "entry-abd");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 4 + 12 + 14);
        // 时间序仍由前缀保证
        let later = stable_message_id(1_796_200_000_000, "entry-abc");
        assert!(a < later);
    }
}
