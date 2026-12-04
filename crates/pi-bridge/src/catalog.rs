//! The model/provider catalog: a dedicated `pi --mode rpc` child answers
//! `get_available_models`, translated into the shapes the desktop's pickers read
//! (`crates/session-view/src/pickers/mod.rs load_models/load_providers`):
//!
//! - `GET /api/model` → `[{id, providerID, name, capabilities:{tools}, limit:{context}}]`
//!   (no `time.released` field → the desktop never hides it);
//! - `GET /api/provider` → `[{id, name}]` (provider order + display names);
//! - `PI_BRIDGE_DEFAULT_MODEL` (`provider/model`) sorts first and names `/api/config`'s
//!   configured model, so the desktop's `fallback_model` picks a working default.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::pi_rpc::PiRpc;

pub struct Catalog {
    pi: PiRpc,
    cache: Mutex<Option<(Instant, Vec<serde_json::Value>)>>,
    commands_cache: Mutex<Option<(Instant, Vec<serde_json::Value>)>>,
    /// Resolved once from the child's `get_state`: the model pi itself starts with
    /// (its settings default, plus `PI_PROVIDER`/`PI_MODEL` when the bridge's environment
    /// carries them). `--default-model` overrides this when given.
    pi_default: Mutex<Option<(String, String)>>,
    override_default: Option<String>,
}

const CACHE_TTL: Duration = Duration::from_secs(300);

impl Catalog {
    pub fn spawn(pi_bin: &str, cwd: &Path, session_dir: &Path, override_default: Option<String>) -> Result<Self, String> {
        let pi = PiRpc::spawn(
            pi_bin,
            cwd,
            &["--session-dir".to_string(), session_dir.display().to_string()],
            &[],
        )?;
        Ok(Catalog {
            pi,
            cache: Mutex::new(None),
            commands_cache: Mutex::new(None),
            pi_default: Mutex::new(None),
            override_default,
        })
    }

    /// The model pi itself starts with, read from the child's `get_state` once.
    async fn default_model(&self) -> Option<(String, String)> {
        if let Some(guard) = self.pi_default.lock().ok().and_then(|g| g.clone()) {
            return Some(guard);
        }
        let state = self.pi.request(serde_json::json!({ "type": "get_state" })).await.ok()?;
        let model = state.data.get("model")?;
        let id = model.get("id").and_then(|v| v.as_str())?.to_owned();
        let provider = model.get("provider").and_then(|v| v.as_str())?.to_owned();
        let resolved = Some((provider, id));
        if let Ok(mut slot) = self.pi_default.lock() {
            *slot = resolved.clone();
        }
        resolved
    }

    /// The desktop's model list, ordered with the effective default first.
    pub async fn models(&self) -> Vec<serde_json::Value> {
        let raw = self.raw_models().await.unwrap_or_default();
        let mut list: Vec<serde_json::Value> = raw
            .iter()
            .map(|m| {
                // Reasoning models expose pi's thinking levels as the picker's efforts:
                // the desktop sends the chosen one back as `model.variant`, which the
                // session route maps to `set_thinking_level` (pi docs rpc-commands.md).
                let reasoning = m.get("reasoning").and_then(|r| r.as_bool()).unwrap_or(false);
                let mut entry = serde_json::json!({
                    "id": m.get("id").cloned().unwrap_or(serde_json::Value::Null),
                    "providerID": m.get("provider").cloned().unwrap_or(serde_json::Value::Null),
                    "name": m.get("name").cloned().unwrap_or(serde_json::Value::Null),
                    "capabilities": { "tools": true },
                    "limit": { "context": m.get("contextWindow").cloned().unwrap_or(serde_json::Value::Null) },
                });
                if reasoning {
                    entry["variants"] = json!(["off", "minimal", "low", "medium", "high"]);
                }
                entry
            })
            .collect();
        let effective = self.effective_default().await;
        if let Some((provider, id)) = effective
            && let Some(pos) = list
                .iter()
                .position(|m| m["providerID"] == *provider && m["id"] == *id)
        {
            let first = list.remove(pos);
            list.insert(0, first);
        }
        list
    }

    /// `--default-model` when given, else what the pi child itself starts with.
    async fn effective_default(&self) -> Option<(String, String)> {
        if let Some(default) = &self.override_default {
            // "provider/model"; the model id itself may carry slashes ("zhipu/glm-…").
            return match default.split_once('/') {
                Some((p, i)) => Some((p.to_string(), i.to_string())),
                None => Some((default.clone(), default.clone())),
            };
        }
        self.default_model().await
    }

    /// Unique providers in catalog order.
    pub async fn providers(&self) -> Vec<serde_json::Value> {
        let raw = self.raw_models().await.unwrap_or_default();
        let mut seen = Vec::new();
        for m in &raw {
            let id = m.get("provider").and_then(|v| v.as_str()).unwrap_or("");
            if !id.is_empty() && !seen.iter().any(|v: &serde_json::Value| v["id"] == *id) {
                seen.push(serde_json::json!({ "id": id, "name": id }));
            }
        }
        seen
    }

    /// `/api/config`'s document list: one document naming the configured model, when known.
    pub async fn config_documents(&self) -> Vec<serde_json::Value> {
        match self.effective_default().await {
            Some((provider, id)) => {
                vec![serde_json::json!({
                    "type": "document",
                    "info": { "model": { "providerID": provider, "model": id, "variant": "" } },
                })]
            }
            None => Vec::new(),
        }
    }

    /// pi's commands (extension commands, prompt templates, skills) as the desktop's
    /// `/api/command` list: `[{name, description}]`. Cached like the models.
    pub async fn commands(&self) -> Vec<serde_json::Value> {
        if let Ok(guard) = self.commands_cache.lock()
            && let Some((at, list)) = guard.as_ref()
            && at.elapsed() < CACHE_TTL
        {
            return list.clone();
        }
        let Ok(response) = self.pi.request(serde_json::json!({ "type": "get_commands" })).await else {
            return Vec::new();
        };
        if !response.success {
            return Vec::new();
        }
        let commands: Vec<serde_json::Value> = response
            .data
            .get("commands")
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let name = c.get("name").and_then(|n| n.as_str())?;
                        let description = c.get("description").and_then(|d| d.as_str()).unwrap_or("");
                        Some(serde_json::json!({ "name": name, "description": description }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Bridge-side commands: pi controls that the model must not see as prompts. A user
        // skill with the same name is shadowed by the bridge (dispatch checks these first).
        let bridge = [
            ("export", "Export the session to an HTML file (pi export_html)"),
            ("thinking", "Show or set the thinking level: /thinking [off|minimal|low|medium|high]"),
            ("auto-compact", "Toggle auto compaction: /auto-compact [on|off]"),
            ("auto-retry", "Toggle auto retry on transient errors: /auto-retry [on|off]"),
            ("steering", "Show or set steering delivery: /steering [all|one-at-a-time]"),
            ("follow-up", "Show or set follow-up delivery: /follow-up [all|one-at-a-time]"),
            ("clear-queue", "Clear queued messages (bridge inbox + pi steering/follow-up)"),
        ];
        let mut all = commands;
        for (name, description) in bridge {
            if !all.iter().any(|c| c["name"] == name) {
                all.push(serde_json::json!({ "name": name, "description": description }));
            }
        }
        if let Ok(mut guard) = self.commands_cache.lock() {
            *guard = Some((Instant::now(), all.clone()));
        }
        all
    }

    async fn raw_models(&self) -> Result<Vec<serde_json::Value>, String> {
        if let Ok(guard) = self.cache.lock()
            && let Some((at, list)) = guard.as_ref()
            && at.elapsed() < CACHE_TTL
        {
            return Ok(list.clone());
        }
        let response = self.pi.request(serde_json::json!({ "type": "get_available_models" })).await?;
        if !response.success {
            return Err(response.error.unwrap_or_else(|| "get_available_models failed".into()));
        }
        let models = response
            .data
            .get("models")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default();
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some((Instant::now(), models.clone()));
        }
        Ok(models)
    }
}
