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
        let display = friendly_input(tool, &input);
        let resources = resources_of(tool, &input);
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
            "resources": resources,
            "message": format!("pi 请求执行 {tool}"),
            "metadata": { "input": display },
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
/// What the approval card shows (`metadata.input`). The desktop renders it as generic
/// `key: value` lines and JSON-stringifies non-string values (`pending.rs parse_permission`),
/// so pi's `edit` input (`{edits:[{oldText,newText}]}`) showed as one escaped JSON blob and
/// `write` as a wall of content. Curate readable strings per tool; unknown tools pass through
/// (bash's `{command}` already renders fine).
fn friendly_input(tool: &str, input: &serde_json::Value) -> serde_json::Value {
    fn clip(s: &str, n: usize) -> String {
        if s.chars().count() > n { format!("{}…", s.chars().take(n).collect::<String>()) } else { s.to_owned() }
    }
    let path_of = |v: &serde_json::Value| {
        ["filePath", "path", "file"].iter().find_map(|k| v.get(*k).and_then(|p| p.as_str())).map(str::to_owned)
    };
    // The desktop renders metadata.input by iterating the parsed object — a BTreeMap, so keys
    // come out in LEXICOGRAPHIC order, not insertion order (pending.rs). Number-prefixed keys
    // force the display order; diff values start with a newline so - / + blocks begin on their
    // own lines and long wrapped rows stay readable.
    let mut out = serde_json::Map::new();
    match tool {
        "edit" | "patch" => {
            if let Some(path) = path_of(input) {
                out.insert("1. 文件".into(), path.into());
            }
            if let Some(edits) = input.get("edits").and_then(|e| e.as_array()) {
                out.insert("2. 修改".into(), format!("共 {} 处", edits.len()).into());
                for (i, edit) in edits.iter().take(3).enumerate() {
                    let old = edit.get("oldText").and_then(|v| v.as_str()).unwrap_or("");
                    let new = edit.get("newText").and_then(|v| v.as_str()).unwrap_or("");
                    out.insert(format!("{}. 修改 {}", i + 3, i + 1), format!("\n- {}\n+ {}", clip(old, 300), clip(new, 300)).into());
                }
                if edits.len() > 3 {
                    out.insert("9. …".into(), format!("还有 {} 处未显示", edits.len() - 3).into());
                }
            } else {
                // opencode 形（oldString/newString）
                for (n, k) in ["oldString", "newString"].iter().enumerate() {
                    if let Some(v) = input.get(k).and_then(|v| v.as_str()) {
                        let sign = if *k == "oldString" { "-" } else { "+" };
                        out.insert(format!("{}. {k}", n + 2), format!("\n{sign} {}", clip(v, 300)).into());
                    }
                }
            }
        }
        "write" => {
            if let Some(path) = path_of(input) {
                out.insert("1. 文件".into(), path.into());
            }
            if let Some(content) = input.get("content").and_then(|v| v.as_str()) {
                out.insert("2. 内容".into(), format!("{} 行", content.lines().count()).into());
                out.insert("3. 预览".into(), format!("\n{}", clip(content, 400)).into());
            }
        }
        _ => {}
    }
    if out.is_empty() { input.clone() } else { serde_json::Value::Object(out) }
}

fn resources_of(tool: &str, input: &serde_json::Value) -> Vec<String> {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
            .map(str::to_owned)
            .into_iter()
            .collect::<Vec<_>>()
    };
    match tool {
        // bash 的命令已在 input 区完整展示；resources 再放一遍会重复渲染（权限卡底部
        // 的 patterns 区），这里只留工具名。文件类工具保留路径——它是 always-allow 的语义对象。
        "write" | "edit" | "patch" => pick(&["filePath", "path", "file"]),
        _ => Vec::new(),
    }
    .into_iter()
    .chain(std::iter::once(tool.to_owned()))
    .collect()
}

#[cfg(test)]
mod friendly_input_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_becomes_readable_lines() {
        let input = json!({
            "path": "/src/main.rs",
            "edits": [
                { "oldText": "let a = 1;", "newText": "let a = 2;" },
                { "oldText": "b()", "newText": "c()" },
            ],
        });
        let out = friendly_input("edit", &input);
        assert_eq!(out["1. 文件"], "/src/main.rs");
        assert_eq!(out["2. 修改"], "共 2 处");
        assert!(out["3. 修改 1"].as_str().unwrap().contains("- let a = 1;"));
        assert!(out["3. 修改 1"].as_str().unwrap().contains("+ let a = 2;"));
        // 键名字典序 == 显示顺序
        let keys: Vec<_> = out.as_object().unwrap().keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        // 不再有 JSON 转义团
        assert!(!out.to_string().contains("\\\"newText\\\""));
    }

    #[test]
    fn write_summarizes_content() {
        let input = json!({ "filePath": "/a.rs", "content": "l1\nl2\nl3" });
        let out = friendly_input("write", &input);
        assert_eq!(out["1. 文件"], "/a.rs");
        assert_eq!(out["2. 内容"], "3 行");
    }

    #[test]
    fn unknown_tools_pass_through() {
        let input = json!({ "command": "ls" });
        assert_eq!(friendly_input("bash", &input), input);
    }

    #[test]
    fn long_edits_are_clipped_and_capped() {
        let long = "x".repeat(1000);
        let edits: Vec<_> = (0..5).map(|_| json!({ "oldText": long, "newText": "y" })).collect();
        let out = friendly_input("edit", &json!({ "path": "/f", "edits": edits }));
        assert_eq!(out["2. 修改"], "共 5 处");
        assert!(out.get("5. 修改 3").is_some() && out.get("6. 修改 4").is_none());
        assert!(out["9. …"].as_str().unwrap().contains('2'));
        assert!(out["3. 修改 1"].as_str().unwrap().chars().count() < 700);
    }
}
