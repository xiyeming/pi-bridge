//! Virtual subagent sessions (plan A): pi-subagents runs children **in-process** inside the
//! `subagent` tool, so there is no pi child process to bridge — but its structured progress
//! (`tool_execution_update.partialResult.details`, forwarded verbatim by pi RPC) names every
//! child (`agent`, `sessionName`, `sessionFile`, per-child `state`), which is everything the
//! desktop's subagent UI needs (`features/subagents`, `opencode-kit/src/model/mod.rs:269`):
//!
//! - a child session in the registry with `parentID` = the calling session,
//! - `session.created` + `session.execution.{started,succeeded,failed,interrupted}` SSE,
//! - the parent's tool part carrying `metadata.sessionID` so its timeline row opens the child,
//! - a transcript served from `GET /api/session/{vid}/message`.
//!
//! Shapes (pi-subagents 0.90, `runs/foreground/execution.js`, `workflows/workflow-child-summary.js`):
//! - single:   `details { mode:"single", progress:[{index,agent,sessionName,sessionFile,status,
//!               currentTool,recentTools,recentOutput,toolCount,tokens,durationMs}],
//!               results:[{messages,usage,progressSummary}] }`
//! - workflow: `details { mode:"workflow", runId, workflowChildren:{ children:[{childId,state,
//!               runId,agent,sessionName,sessionFile,model,currentTool,toolCount,tokens}] } }`

use serde_json::{json, Value};

/// Where one child stands. Terminal states map to the desktop's `session.execution.*` outcomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChildState {
    Running,
    Completed,
    Failed,
    Stopped,
}

impl ChildState {
    /// pi-subagents status words (`TERMINAL_STATES` in workflow-child-summary.js plus the
    /// single-mode progress statuses) → our four states.
    fn of(status: &str) -> ChildState {
        match status {
            "completed" | "success" | "succeeded" => ChildState::Completed,
            "failed" | "error" | "rejected" | "timed-out" | "timed_out" => ChildState::Failed,
            "stopped" | "paused" | "detached" | "aborted" => ChildState::Stopped,
            _ => ChildState::Running,
        }
    }

    pub fn terminal(self) -> bool {
        self != ChildState::Running
    }
}

/// One child row distilled from a `details` snapshot.
#[derive(Clone, Debug)]
pub struct ChildRow {
    /// Stable within the call: the progress index ("0") or the workflow childId.
    pub key: String,
    pub agent: String,
    /// Display title: the child's session name, else its agent, else the key.
    pub label: String,
    pub session_file: Option<String>,
    pub state: ChildState,
    /// One synthesized progress line for the running transcript (`currentTool`, counters).
    pub activity: String,
    /// Tail of the child's recent output, for the running transcript's text.
    pub recent_output: String,
}

fn s(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_owned()
}

/// The bounded `recentOutput` stream (strings or `{text}` blocks) as one text.
fn recent_output(p: &Value) -> String {
    p.get("recentOutput")
        .and_then(|r| r.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.as_str().map(str::to_owned).or_else(|| r.get("text").and_then(|t| t.as_str()).map(str::to_owned)))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn activity_line(p: &Value) -> String {
    let mut bits = Vec::new();
    if let Some(tool) = p.get("currentTool").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
        bits.push(format!("⚙ {tool}"));
    }
    if let Some(n) = p.get("toolCount").and_then(|n| n.as_u64()).filter(|n| *n > 0) {
        bits.push(format!("{n} tool calls"));
    }
    if let Some(ms) = p.get("durationMs").and_then(|n| n.as_u64()).filter(|n| *n >= 1000) {
        bits.push(format!("{}s", ms / 1000));
    }
    bits.join(" · ")
}

/// Every child a `details` snapshot names, in a stable order. Unknown/absent modes give none
/// (the tool call still renders as a plain tool row, exactly as before).
pub fn rows_from_details(details: &Value) -> Vec<ChildRow> {
    let row = |key: String, p: &Value, state: ChildState| {
        let agent = s(p, "agent");
        let session_name = s(p, "sessionName");
        let label = if !session_name.is_empty() { session_name } else if !agent.is_empty() { agent.clone() } else { key.clone() };
        ChildRow {
            key,
            agent,
            label,
            session_file: p.get("sessionFile").and_then(|f| f.as_str()).filter(|f| !f.is_empty()).map(str::to_owned),
            state,
            activity: activity_line(p),
            recent_output: recent_output(p),
        }
    };
    match details.get("mode").and_then(|m| m.as_str()) {
        Some("single") => details
            .get("progress")
            .and_then(|p| p.as_array())
            .map(|rows| {
                rows.iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let key = p.get("index").and_then(|n| n.as_u64()).map(|n| n.to_string()).unwrap_or_else(|| i.to_string());
                        row(key, p, ChildState::of(p.get("status").and_then(|t| t.as_str()).unwrap_or("running")))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        Some("workflow") => details
            .pointer("/workflowChildren/children")
            .and_then(|c| c.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|p| {
                        let key = p.get("childId").and_then(|k| k.as_str()).filter(|k| !k.is_empty())?;
                        Some(row(key.to_owned(), p, ChildState::of(p.get("state").and_then(|t| t.as_str()).unwrap_or("running"))))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The deterministic virtual session id: stable across updates (and rebuildable after a
/// bridge restart), unique per (parent, call, child).
pub fn virtual_id(parent_sid: &str, call_id: &str, key: &str) -> String {
    fn short(text: &str) -> String {
        // Tool-call ids can be multi-kilobyte provider blobs; keep ids readable and bounded.
        let tail: String = text.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(24).collect();
        if tail.is_empty() { "x".into() } else { tail }
    }
    format!("sub-{}-{}-{}", short(parent_sid), short(call_id), short(key))
}

/// The in-progress transcript for a running child: one live assistant message with the
/// activity line and the recent-output tail. Replaced wholesale on every sync and by the real
/// transcript at the end, so it stays a single synthetic message.
pub fn running_mirror(row: &ChildRow, vid: &str, created_ms: i64) -> Vec<Value> {
    let mut text = String::new();
    if !row.activity.is_empty() {
        text.push_str(&row.activity);
    }
    if !row.recent_output.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&row.recent_output);
    }
    if text.is_empty() {
        text.push_str("(running…)");
    }
    vec![json!({
        "id": format!("msg_{vid}_live"),
        "type": "assistant",
        "content": [{ "type": "text", "text": text }],
        "time": { "created": created_ms },
        "cost": 0.0,
        "tokens": Value::Null,
        "error": Value::Null,
    })]
}

/// The final transcript from `results[i].messages` (pi AgentMessage[], the shape the session
/// file's `message` entries wrap): user / assistant / toolResult roles, text / thinking /
/// toolCall blocks. Mirrors `rebuild_mirror_from_pi_file`'s output shapes.
pub fn messages_to_mirror(messages: &[Value], vid: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    // toolCallId → index of the assistant message that asked, to attach toolResults.
    let mut tools: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut last_ts: i64 = 0;
    for (n, message) in messages.iter().enumerate() {
        let role = message.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let mut ts = message.get("timestamp").and_then(|t| t.as_i64()).unwrap_or(-1);
        if ts <= last_ts {
            ts = last_ts + 1;
        }
        last_ts = ts;
        let id = crate::session::stable_message_id(ts, &format!("{vid}_{n}"));
        match role {
            "user" => {
                let text = blocks_text(message);
                out.push(json!({ "id": id, "type": "user", "text": text, "time": { "created": ts } }));
            }
            "assistant" => {
                let mut content = Vec::new();
                if let Some(blocks) = message.get("content").and_then(|c| c.as_array()) {
                    for block in blocks {
                        match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                            "text" => content.push(json!({ "type": "text", "text": block.get("text").and_then(|t| t.as_str()).unwrap_or("") })),
                            "thinking" => content.push(json!({
                                "type": "reasoning",
                                "text": block.get("text").and_then(|t| t.as_str()).unwrap_or(""),
                                "time": { "created": ts, "completed": ts },
                            })),
                            "toolCall" => {
                                let call_id = block.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                                if !call_id.is_empty() {
                                    tools.insert(call_id.clone(), out.len());
                                }
                                content.push(json!({
                                    "type": "tool",
                                    "id": call_id,
                                    "name": block.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                    "state": { "status": "running", "input": block.get("arguments").cloned().unwrap_or(json!({})), "metadata": {} },
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                let error = if message.get("stopReason").and_then(|v| v.as_str()) == Some("error") {
                    json!({ "message": message.get("errorMessage").and_then(|v| v.as_str()).unwrap_or("the step failed") })
                } else {
                    Value::Null
                };
                let usage = message.get("usage").filter(|u| u.is_object()).cloned().unwrap_or(Value::Null);
                out.push(json!({
                    "id": id,
                    "type": "assistant",
                    "content": content,
                    "model": Value::Null,
                    "time": { "created": ts, "completed": ts },
                    "cost": usage.pointer("/cost/total").cloned().unwrap_or(json!(0.0)),
                    "tokens": crate::session::opencode_tokens_pub(&usage),
                    "error": error,
                }));
            }
            "toolResult" => {
                let call_id = message.get("toolCallId").and_then(|v| v.as_str()).unwrap_or("");
                let output = blocks_text(message);
                let is_error = message.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(&idx) = tools.get(call_id)
                    && let Some(assistant) = out.get_mut(idx)
                    && let Some(parts) = assistant.get_mut("content").and_then(|c| c.as_array_mut())
                {
                    for part in parts.iter_mut() {
                        if part.get("type").and_then(|t| t.as_str()) == Some("tool")
                            && part.get("id").and_then(|i| i.as_str()) == Some(call_id)
                        {
                            part["state"]["status"] = Value::String(if is_error { "error".into() } else { "completed".into() });
                            part["state"]["metadata"] = json!({ "output": output });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn blocks_text(message: &Value) -> String {
    message
        .get("content")
        .and_then(|c| c.as_array())
        .map(|blocks| blocks.iter().filter_map(|b| b.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join(""))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pi-subagents single-mode update (`runs/foreground/execution.js` emitUpdateSnapshot).
    fn single_details(status: &str) -> Value {
        json!({
            "mode": "single",
            "results": [{ "messages": [] }],
            "progress": [{
                "index": 0,
                "agent": "reviewer",
                "sessionName": "review the diff",
                "sessionFile": "/tmp/pi-sessions/2026_x.jsonl",
                "status": status,
                "currentTool": "read",
                "recentOutput": ["looking at fs.rs"],
                "toolCount": 3,
                "tokens": 1200,
                "durationMs": 4200,
            }],
        })
    }

    #[test]
    fn single_mode_row() {
        let rows = rows_from_details(&single_details("running"));
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.key, "0");
        assert_eq!(row.agent, "reviewer");
        assert_eq!(row.label, "review the diff");
        assert_eq!(row.session_file.as_deref(), Some("/tmp/pi-sessions/2026_x.jsonl"));
        assert_eq!(row.state, ChildState::Running);
        assert!(row.activity.contains("read"));
        assert_eq!(row.recent_output, "looking at fs.rs");
    }

    #[test]
    fn terminal_states_map() {
        assert_eq!(rows_from_details(&single_details("completed"))[0].state, ChildState::Completed);
        assert_eq!(rows_from_details(&single_details("failed"))[0].state, ChildState::Failed);
        assert_eq!(rows_from_details(&single_details("stopped"))[0].state, ChildState::Stopped);
        assert_eq!(rows_from_details(&single_details("running"))[0].state, ChildState::Running);
    }

    #[test]
    fn workflow_mode_rows() {
        let details = json!({
            "mode": "workflow",
            "runId": "wf-1",
            "workflowChildren": { "children": [
                { "childId": "build", "state": "completed", "agent": "builder", "sessionName": "build it" },
                { "childId": "test", "state": "running", "agent": "tester", "currentTool": "bash", "toolCount": 2 },
            ]},
        });
        let rows = rows_from_details(&details);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, "build");
        assert_eq!(rows[0].state, ChildState::Completed);
        assert_eq!(rows[1].key, "test");
        assert_eq!(rows[1].state, ChildState::Running);
        assert_eq!(rows[1].label, "tester");
    }

    #[test]
    fn unknown_mode_gives_no_rows() {
        assert!(rows_from_details(&json!({ "mode": "mystery" })).is_empty());
        assert!(rows_from_details(&json!({})).is_empty());
        assert!(rows_from_details(&Value::Null).is_empty());
    }

    #[test]
    fn virtual_ids_are_stable_and_bounded() {
        let a = virtual_id("ses_abc", "call_123", "0");
        assert_eq!(a, virtual_id("ses_abc", "call_123", "0"));
        assert_ne!(a, virtual_id("ses_abc", "call_123", "1"));
        // Multi-kilobyte provider call ids stay bounded.
        let long = "c".repeat(4096);
        assert!(virtual_id("ses_abc", &long, "0").len() < 80);
    }

    #[test]
    fn messages_convert_with_tool_results() {
        let messages = json!([
            { "role": "user", "content": [{ "type": "text", "text": "do it" }], "timestamp": 1000 },
            { "role": "assistant", "content": [
                { "type": "thinking", "text": "hmm" },
                { "type": "text", "text": "on it" },
                { "type": "toolCall", "id": "t1", "name": "read", "arguments": { "path": "a.rs" } },
            ], "timestamp": 1001, "usage": { "cost": { "total": 0.5 } } },
            { "role": "toolResult", "toolCallId": "t1", "content": [{ "type": "text", "text": "file body" }], "isError": false, "timestamp": 1002 },
            { "role": "assistant", "content": [{ "type": "text", "text": "done" }], "timestamp": 1003, "stopReason": "error", "errorMessage": "boom" },
        ]);
        let out = messages_to_mirror(messages.as_array().unwrap(), "sub-x");
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["type"], "user");
        assert_eq!(out[0]["text"], "do it");
        let assistant = &out[1];
        assert_eq!(assistant["content"][0]["type"], "reasoning");
        assert_eq!(assistant["content"][2]["type"], "tool");
        assert_eq!(assistant["content"][2]["state"]["status"], "completed");
        assert_eq!(assistant["content"][2]["state"]["metadata"]["output"], "file body");
        assert_eq!(assistant["cost"], json!(0.5));
        assert_eq!(out[2]["error"]["message"], "boom");
        // Strictly increasing timestamps even when pi repeats one.
        assert!(out[1]["time"]["created"].as_i64().unwrap() > out[0]["time"]["created"].as_i64().unwrap());
    }

    #[test]
    fn running_mirror_has_activity_and_output() {
        let rows = rows_from_details(&single_details("running"));
        let mirror = running_mirror(&rows[0], "sub-x", 1000);
        assert_eq!(mirror.len(), 1);
        let text = mirror[0]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("read"));
        assert!(text.contains("looking at fs.rs"));
    }
}
