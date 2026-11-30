//! The permission approval loop:
//!
//! ```text
//! pi child (approval extension, tool_call) ──POST /internal/permission──▶ ┌───────────────┐
//!        ▲ holds the HTTP response open                                   │ pending map   │
//!        │                                                                │ + SSE ask     │
//!   approve/reject ◀── POST /api/session/{id}/permission/{request}/reply ──┴──── 桌面 UI ──┘
//! ```
//!
//! Shapes (from `crates/opencode-kit/src/model/pending.rs parse_permission` +
//! `client.rs reply_permission`):
//! - pending: `{id, sessionID, action, resources[], message, metadata:{input}}`
//! - SSE `permission.asked` carries the same object (`data.sessionID` routes it);
//! - reply body `{"decision": "once"|"always"|"reject"}`;
//! - SSE `permission.replied` `{requestID, sessionID}` clears the desktop's pending UI.
//!
//! `always` remembers `(session, tool)` in memory: later calls of the same tool in the same
//! session skip the ask until the bridge restarts.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;
use uuid::Uuid;

pub const ASK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug)]
pub enum Decision {
    Approve { always: bool },
    Reject { reason: String },
}

struct Pending {
    session: String,
    tool: String,
    input: serde_json::Value,
    reply_tx: Option<oneshot::Sender<Decision>>,
}

/// Shared cell; cloned per handler without cloning pending state.
#[derive(Clone, Default)]
pub struct PermissionHub {
    inner: std::sync::Arc<HubInner>,
}

#[derive(Default)]
struct HubInner {
    pending: Mutex<HashMap<String, Pending>>,
    /// (session, tool) pairs approved with "always".
    always: Mutex<HashSet<(String, String)>>,
}

impl PermissionHub {
    /// Whether (session, tool) was approved with "always" earlier in this bridge lifetime.
    fn always_allowed_impl(inner: &HubInner, session: &str, tool: &str) -> bool {
        inner
            .always
            .lock()
            .map(|set| set.contains(&(session.to_owned(), tool.to_owned())))
            .unwrap_or(false)
    }

    fn remember_always(inner: &HubInner, session: &str, tool: &str) {
        if let Ok(mut set) = inner.always.lock() {
            set.insert((session.to_owned(), tool.to_owned()));
        }
    }

    /// Asks the desktop and waits for the user's decision. `on_ask` publishes the SSE record
    /// (kept as a closure so this module stays decoupled from the hub's event shapes).
    pub async fn ask(
        &self,
        session: &str,
        _call_id: &str,
        tool: &str,
        input: serde_json::Value,
        on_ask: &(dyn Fn(&str, &str, serde_json::Value) + Send + Sync),
    ) -> Decision {
        if Self::always_allowed_impl(&self.inner, session, tool) {
            return Decision::Approve { always: false };
        }
        let id = format!("per_{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        {
            let Ok(mut pending) = self.inner.pending.lock() else {
                return Decision::Reject { reason: "审批队列不可用".into() };
            };
            pending.insert(
                id.clone(),
                Pending { session: session.to_owned(), tool: tool.to_owned(), input, reply_tx: Some(tx) },
            );
        }

        // parse_permission's shape; `metadata.input` is what the approval UI renders.
        let data = json!({
            "id": id,
            "sessionID": session,
            "action": tool,
            "resources": resources_of(tool, &self.inner.pending.lock().ok().and_then(|p| p.get(&id).map(|x| x.input.clone())).unwrap_or_default()),
            "message": format!("pi 请求执行 {tool}"),
            "metadata": { "input": self.inner.pending.lock().ok().and_then(|p| p.get(&id).map(|x| x.input.clone())).unwrap_or_default() },
        });
        on_ask(&id, tool, data);

        let wait = tokio::time::timeout(ASK_TIMEOUT, rx).await;
        self.inner.pending.lock().ok().map(|mut p| p.remove(&id));

        match wait {
            Ok(Ok(Decision::Approve { always })) => {
                if always {
                    Self::remember_always(&self.inner, session, tool);
                }
                Decision::Approve { always }
            }
            Ok(Ok(reject @ Decision::Reject { .. })) => reject,
            Ok(Err(_)) | Err(_) => Decision::Reject { reason: "审批超时（10 分钟未响应）".into() },
        }
    }

    /// `POST …/permission/{request}/reply`. `false` when the id is unknown (already answered).
    pub fn reply(&self, request: &str, decision: Decision) -> bool {
        let Ok(mut pending) = self.inner.pending.lock() else { return false };
        if let Some(p) = pending.remove(request)
            && let Some(tx) = p.reply_tx
        {
            let _ = tx.send(decision);
            return true;
        }
        false
    }

    /// Open requests for one session (`GET /api/session/{id}/permission`).
    pub fn pending_for(&self, session: &str) -> Vec<serde_json::Value> {
        let Ok(pending) = self.inner.pending.lock() else { return Vec::new() };
        pending
            .iter()
            .filter(|(_, p)| p.session == session)
            .map(|(id, p)| {
                json!({
                    "id": id,
                    "sessionID": p.session,
                    "action": p.tool,
                    "resources": resources_of(&p.tool, &p.input),
                    "message": format!("pi 请求执行 {}", p.tool),
                    "metadata": { "input": p.input },
                })
            })
            .collect()
    }
}

/// The resources list the approval card shows: the file a write touches, the command a bash
/// runs, else the tool name itself.
fn resources_of(tool: &str, input: &serde_json::Value) -> Vec<String> {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
            .map(str::to_owned)
            .into_iter()
            .collect::<Vec<_>>()
    };
    match tool {
        "bash" => pick(&["command"]),
        "write" | "edit" | "patch" => pick(&["filePath", "path", "file"]),
        _ => Vec::new(),
    }
    .into_iter()
    .chain(std::iter::once(tool.to_owned()))
    .collect()
}
