//! Session REST endpoints: create/list/read/prompt/interrupt, backed by the pi registry.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::session::SessionMeta;
use crate::state::AppState;

/// `POST /api/session` — body `{id, location:{directory}, agent?, model?}` from
/// `create_session_as` (client.rs:510): the desktop mints the session id itself and immediately
/// prompts `/api/session/{that-id}/prompt`, so we must adopt its id, not mint one.
pub async fn create_session(State(state): State<Arc<AppState>>, body: Json<Value>) -> Response {
    let wanted_id = body.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let directory = body
        .pointer("/location/directory")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.default_project.directory)
        .to_owned();
    // Resolve (and register) the project for the session's directory.
    let _ = state.projects.resolve(&directory);
    let agent = body.get("agent").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("build").to_owned();
    match state.registry.create_session(wanted_id, &directory, &agent) {
        Ok(session) => {
            let Ok(meta) = session.meta.lock().map(|m| m.clone()) else {
                return api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned");
            };
            // Root-session birth notice (the desktop's `apply_created` only tracks children).
            state.registry.hub.publish(
                "session.created",
                json!({
                    "sessionID": meta.id,
                    "projectID": state.projects.resolve(&meta.directory).id,
                    "title": meta.title,
                    "time": { "created": meta.created_ms },
                }),
            );
            (StatusCode::OK, Json(session_json(&state, &meta))).into_response()
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// `DELETE /api/session/{id}` — the desktop rolls a failed start back with this, and the
/// session menu deletes with it. Broadcasts `session.deleted` — WITHOUT it the desktop never
/// removes the entry from its list (it only re-fetches on reconnect).
pub async fn delete_session(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let existed = state.registry.session(&id).is_some();
    match state.registry.remove_session(&id) {
        Ok(()) => {
            if existed {
                state.registry.hub.publish("session.deleted", json!({ "sessionID": id }));
                // `session.deleted` alone does NOT make the desktop refetch its list (only a
                // new root session does — `recent_page.rs reloads_on`), and its own Hide only
                // covers the deleting window. Nudge the reload with a `session.created` for a
                // session that STILL exists (`apply_created` updates nothing for it — no
                // parent — but the 250ms-later refetch returns the list without the deleted
                // one, and `sessions_listed` replaces the list wholesale).
                let survivor = state.registry.list().into_iter().next().map(|m| m.id);
                if let Some(survivor) = survivor {
                    let project_id = state.projects.resolve(&state.default_project.directory).id;
                    state.registry.hub.publish(
                        "session.created",
                        json!({
                            "sessionID": survivor,
                            "projectID": project_id,
                            "time": { "created": crate::state::now_secs() },
                        }),
                    );
                }
                // NOTE: the desktop's selected-project session cache (`home_project_sessions`)
                // is invalidated by the PI-PATCH in its session.deleted handler — no bridge
                // event or health-cycle nudge can reach it (a one-shot /api/info 503 + SSE
                // close raced the event delivery and was removed).
            }
            (StatusCode::OK, Json(json!({}))).into_response()
        }
        Err(e) => api_error(StatusCode::NOT_FOUND, &e),
    }
}

/// `GET /api/session` query params the desktop sends (`client.rs:582,605`,
/// `inbox/model.rs:694`): `parentID` (`null` = root sessions only, an id = that session's
/// direct children), `archived`, `order`, `limit`.
#[derive(serde::Deserialize)]
pub struct SessionListQuery {
    #[serde(rename = "parentID")]
    parent_id: Option<String>,
    archived: Option<String>,
    order: Option<String>,
    limit: Option<usize>,
}

pub async fn list_sessions(State(state): State<Arc<AppState>>, Query(q): Query<SessionListQuery>) -> Json<Value> {
    // The bridge has no archive: `archived=true` honestly answers an empty page.
    if q.archived.as_deref() == Some("true") {
        return Json(Value::Array(Vec::new()));
    }
    let mut sessions = state.registry.list();
    match q.parent_id.as_deref() {
        Some("null") => sessions.retain(|m| m.parent.is_none()),
        Some(parent) => sessions.retain(|m| m.parent.as_deref() == Some(parent)),
        None => {}
    }
    if q.order.as_deref() == Some("asc") {
        sessions.reverse();
    }
    if let Some(limit) = q.limit {
        sessions.truncate(limit);
    }
    Json(Value::Array(sessions.iter().map(|m| session_json(&state, m)).collect()))
}

pub async fn get_session(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.registry.session(&id) {
        Some(session) => match session.meta.lock().map(|m| m.clone()) {
            Ok(meta) => (StatusCode::OK, Json(session_json(&state, &meta))).into_response(),
            Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned"),
        },
        None => api_error(StatusCode::NOT_FOUND, "no such session"),
    }
}

/// Transcript page. The desktop asks `?limit=…&order=desc`; the answer MUST be
/// `{"data": [...]}` — `parse_messages` reads only `v["data"]` (a bare array parses as an
/// empty page, which is exactly the "session opens blank" bug). Newest first inside `data`.
pub async fn session_messages(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.registry.session(&id) {
        Some(session) => match session.mirror.lock() {
            Ok(mirror) => {
                let mut messages = mirror.messages.clone();
                messages.reverse();
                (StatusCode::OK, Json(json!({ "data": messages }))).into_response()
            }
            Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "mirror poisoned"),
        },
        None => api_error(StatusCode::NOT_FOUND, "no such session"),
    }
}

/// `POST /api/session/{id}/prompt` — body `{text, …}` from `crates/opencode-kit/src/prompt.rs`.
/// The user bubble is minted here (pi echoes its user message without an id) and pi's own
/// echo is ignored by the translator.
pub async fn submit_prompt(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(text) = body.get("text").and_then(|t| t.as_str()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "prompt needs `text`");
    };
    // Attachments (`Prompt.files`, `prompt.rs FileInput`): blobs ride as `data:` URLs. Images
    // go to pi as ImageContent blocks (`rpc-commands.md` prompt.images); other blobs land in
    // the tmp dir and are named on `Attached file:` lines so the model can read them.
    let (images, display_files, extra_lines) = parse_prompt_files(&state, &body);
    let text_owned;
    let text = if extra_lines.is_empty() {
        text
    } else {
        text_owned = format!("{text}\n{}", extra_lines.join("\n"));
        &text_owned
    };

    // The prompt body carries the desktop's message id (`prompt.rs:151`) and the response must
    // name the same id (`client.rs:362`), or the send counts as failed and the desktop retries —
    // minting a fresh bubble every time. Adopt the given id; mint only when absent.
    let message_id = body
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::session::message_id_at(crate::session::now_ms_pub()));

    // `delivery:"queue"` while a turn runs parks the prompt in the session's inbox
    // (`model/inbox.rs`): no bubble yet — it shows in the queue UI and becomes the user
    // message when delivered (`Registry::deliver_next_queued`). Steer/unspecified prompts
    // keep the immediate path below.
    if body.get("delivery").and_then(|d| d.as_str()) == Some("queue") && session.is_running() {
        let model = body.get("model").and_then(|m| {
            let provider = m.get("providerID").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
            let id = m.get("modelID").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
            Some((provider.to_owned(), id.to_owned()))
        });
        state.registry.queue_prompt(&id, crate::session::QueuedPrompt { id: message_id.clone(), text: text.to_owned(), model, images: images.clone() });
        return (StatusCode::OK, Json(json!({ "data": { "id": message_id } }))).into_response();
    }

    if session.push_user_message_with_files(&message_id, text, &display_files) {
        session.set_title_if_new(text);
        state.registry.persist();
        state.registry.hub.publish(
            "session.user.message",
            json!({
                "sessionID": id,
                "messageID": message_id,
                "text": text,
                "time": { "created": session.created_ms() },
            }),
        );
    }

    // The desktop pins the model with the prompt (`model: {providerID, modelID}` in the body,
    // `crates/opencode-kit/src/prompt.rs`): apply it before prompting.
    if let Some(model) = body.get("model").filter(|m| m.is_object()) {
        let provider = model.get("providerID").and_then(|v| v.as_str()).unwrap_or("");
        let model_id = model.get("modelID").and_then(|v| v.as_str()).unwrap_or("");
        if !provider.is_empty() && !model_id.is_empty()
            && let Ok(pi) = session.ensure_live().await
            && let Err(e) = pi
                .request(serde_json::json!({ "type": "set_model", "provider": provider, "modelId": model_id }))
                .await
        {
            eprintln!("pi-bridge: set_model({provider}/{model_id}) failed: {e}");
        } else {
            session.set_model(provider, model_id);
        }
    }

    let Ok(pi) = session.ensure_live().await else {
        eprintln!("pi-bridge: prompt ensure_live failed for {id}");
        return api_error(StatusCode::BAD_GATEWAY, "could not start the pi agent");
    };
    match pi
        .request_with_timeout({
            let mut cmd = serde_json::json!({ "type": "prompt", "message": text });
            if !images.is_empty() {
                cmd["images"] = serde_json::Value::Array(images.clone());
            }
            cmd
        }, std::time::Duration::from_secs(60))
        .await
    {
        Ok(resp) if resp.success => {
            let _ = &resp;
            (StatusCode::OK, Json(json!({ "data": { "id": message_id } }))).into_response()
        }
        // pi is mid-run: opencode queues prompts, so re-send as steering (pi's queue semantics)
        // instead of failing — the desktop treats a rejected send as lost and retries forever.
        Ok(resp) if resp.error.as_deref().map(|e| e.contains("already processing")).unwrap_or(false) => {
            match pi
                .request({
                    let mut cmd = serde_json::json!({ "type": "prompt", "message": text, "streamingBehavior": "steer" });
                    if !images.is_empty() {
                        cmd["images"] = serde_json::Value::Array(images.clone());
                    }
                    cmd
                })
                .await
            {
                Ok(resp2) if resp2.success => {
                    (StatusCode::OK, Json(json!({ "data": { "id": message_id } }))).into_response()
                }
                Ok(resp2) => api_error(
                    StatusCode::BAD_REQUEST,
                    format!("pi rejected the prompt: {}", resp2.error.unwrap_or_else(|| "unknown".into())),
                ),
                Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
            }
        }
        Ok(resp) => api_error(
            StatusCode::BAD_REQUEST,
            format!("pi rejected the prompt: {}", resp.error.unwrap_or_else(|| "unknown".into())),
        ),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// `POST /api/session/{id}/view` — body `{"idle": …}`; marks the session read. The desktop
/// retries this until it succeeds while opening the page, so a 404 here means the session
/// never opens.
pub async fn mark_viewed(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.registry.session(&id).is_none() {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `POST /api/session/{id}/fork` — body `{"before": "<messageID>"}`（可缺省=末端复制）。
/// 返回新会话的 SessionInfo（opencode 语义：新会话持有到边界为止的历史）。
pub async fn fork_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let before = body.get("before").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let new_id = format!("ses_fork{}", uuid::Uuid::new_v4().simple());

    // Native path (pi RPC `fork`): the child itself branches from the entry and switches onto
    // the new session file; the original file stays untouched. `before` is a bridge message id
    // (`msg_<piEntryId>`), so the entry id is the suffix.
    if let Some(entry_id) = before.and_then(|id| id.strip_prefix("msg_").map(str::to_owned)) {
        match session.ensure_live().await {
            Ok(pi) => {
                let forked = pi.request(json!({ "type": "fork", "entryId": entry_id })).await;
                let forked_ok = matches!(&forked, Ok(r) if r.success && r.data.get("cancelled") != Some(&json!(true)));
                if forked_ok {
                    // pi switched the child onto the fork; read the new file from its state.
                    let state_now = pi.request(json!({ "type": "get_state" })).await;
                    let new_path = state_now.ok().filter(|s| s.success).and_then(|s| {
                        s.data
                            .get("sessionFile")
                            .and_then(|p| p.as_str())
                            .map(PathBuf::from)
                    });
                    if let Some(new_path) = new_path {
                        let same_file = session
                            .pi_session_path()
                            .map(|old| old == new_path)
                            .unwrap_or(false);
                        if !same_file {
                            match session.adopt_fork(&state.registry, &new_id, pi.clone(), new_path) {
                                Ok(forked_session) => {
                                    // The child belongs to the fork now; this session goes cold
                                    // and respawns on its own (unchanged) file on next use.
                                    session.detach_child();
                                    let Ok(meta) = forked_session.meta.lock().map(|m| m.clone()) else {
                                        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned");
                                    };
                                    state.registry.hub.publish(
                                        "session.created",
                                        json!({
                                            "sessionID": meta.id,
                                            "projectID": state.projects.resolve(&meta.directory).id,
                                            "title": meta.title,
                                            "time": { "created": meta.created_ms },
                                        }),
                                    );
                                    return (StatusCode::OK, Json(session_json(&state, &meta))).into_response();
                                }
                                Err(e) => eprintln!("pi-bridge: native fork adopt failed: {e}; falling back"),
                            }
                        } else {
                            eprintln!("pi-bridge: native fork left the same session file; falling back");
                        }
                    } else {
                        eprintln!("pi-bridge: native fork state read failed; falling back");
                    }
                }
                // The child may have switched or half-forked; safest is to detach it so this
                // session respawns on its authoritative stored path.
                session.detach_child();
            }
            Err(e) => eprintln!("pi-bridge: native fork could not warm the child: {e}; falling back"),
        }
    }

    let forked = session.fork_from(&state.registry, &new_id, before);
    let (forked_session, _path) = match forked {
        Ok(ok) => ok,
        Err(message) => return api_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    let Ok(meta) = forked_session.meta.lock().map(|m| m.clone()) else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned");
    };
    state.registry.hub.publish(
        "session.created",
        json!({
            "sessionID": meta.id,
            "projectID": state.projects.resolve(&meta.directory).id,
            "title": meta.title,
            "time": { "created": meta.created_ms },
        }),
    );
    (StatusCode::OK, Json(session_json(&state, &meta))).into_response()
}

/// `POST /api/session/{id}/command` — body `{name, text, …}` (`command_body`): the desktop's
/// `/name args` submission. pi runs extension commands / prompt templates / skills through the
/// `prompt` command with a `/` prefix, so the bridge forwards `/name text` as a prompt.
pub async fn run_command(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(name) = body.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "command needs `name`");
    };
    let args = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    // Bridge-side commands: things pi has no slash command for (they would only confuse the
    // model as prompts). Each answers with a `session.synthetic` notice, like a finished shell.
    if let Some(response) = run_bridge_command(&state, &session, name, args).await {
        return response;
    }
    // `/automation` is bridge-side: pi has no such command, so expand it to the creation
    // template (a replica of opencode's plugin/command/automation.txt, adapted to the
    // injected `automation` tool from pi-bridge-automation.js).
    let message = if name == "automation" {
        format!(
            "Manage this project's automations.\n\nRequest: {args}\n\n\
             Use the `automation` tool: action \"create\" to add one, and \"list\", \"pause\", \"resume\" or \"delete\" to manage them (find ids with \"list\"). \
             Triggers: {{type:\"at\", at: ISO time}} once, {{type:\"every\", every: \"30s/15m/2h/1d\"}}, or {{type:\"cron\", cron: \"m h dom mon dow\"}}, each with an optional tz. \
             Actions: {{type:\"prompt\", prompt, to:{{session: id}}}} to message a session, {{type:\"prompt\", prompt, to:{{subagent: agent}}}} to run a fresh agent, or {{type:\"shell\", command}}. \
             Event triggers and code actions are not supported. If the request is empty, list the automations with their name, trigger, status and next run.\n\n\
             Reply in one line: what changed and when it runs."
        )
    } else if args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    };
    let Ok(pi) = session.ensure_live().await else {
        return api_error(StatusCode::BAD_GATEWAY, "could not start the pi agent");
    };
    // Fire-and-forget like compact: an extension command may open dialogs (forms) and block;
    // its events stream over SSE. `Expect::Command` accepts any 2xx JSON.
    match pi.send_only(serde_json::json!({ "type": "prompt", "message": message })) {
        Ok(()) => (StatusCode::OK, Json(json!({}))).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// Bridge-side `/` commands (`run_command` dispatches before forwarding to pi). Each answers
/// with a `session.synthetic` notice (source "bridge" renders as plain text in the timeline,
/// `model/notice.rs` — not shell/subagent/codemode, no jobID); `None` falls through to pi.
async fn run_bridge_command(
    state: &Arc<AppState>,
    session: &Arc<crate::session::Session>,
    name: &str,
    args: &str,
) -> Option<Response> {
    let sid = session.meta.lock().ok()?.id.clone();
    let arg = args.trim().to_owned();
    // Sends the timeline notice; the command itself never prompts the model.
    let notice = |text: String| {
        state.registry.hub.publish(
            "session.synthetic",
            json!({
                "sessionID": sid,
                "id": format!("evt_{}", uuid::Uuid::new_v4().simple()),
                "text": "",
                "description": text,
                "metadata": { "source": "bridge", "state": "completed" },
            }),
        );
    };
    let pi_for = || async { session.ensure_live().await };

    match name {
        // /export [no args] — pi's export_html into the bridge state dir; the notice carries
        // the path so the desktop timeline shows where the file landed.
        "export" => {
            let Ok(pi) = pi_for().await else {
                notice("export failed: could not start the pi agent".into());
                return Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": "no pi agent" }))).into_response());
            };
            let dir = state.registry.session_dir.join("exports");
            let _ = std::fs::create_dir_all(&dir);
            let stamp = crate::session::chrono_like_timestamp();
            let path = dir.join(format!("{stamp}-{sid}.html"));
            let resp = pi
                .request_with_timeout(
                    json!({ "type": "export_html", "outputPath": path.display().to_string() }),
                    std::time::Duration::from_secs(120),
                )
                .await;
            match resp {
                Ok(r) if r.success => {
                    let written = r
                        .data
                        .get("path")
                        .and_then(|p| p.as_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| path.to_string_lossy().to_string());
                    notice(format!("会话已导出: {written}"));
                    Some((StatusCode::OK, Json(json!({}))).into_response())
                }
                Ok(r) => {
                    notice(format!("导出失败: {}", r.error.unwrap_or_else(|| "unknown".into())));
                    Some((StatusCode::BAD_REQUEST, Json(json!({}))).into_response())
                }
                Err(e) => {
                    notice(format!("导出失败: {e}"));
                    Some((StatusCode::BAD_GATEWAY, Json(json!({}))).into_response())
                }
            }
        }
        // /thinking [off|minimal|low|medium|high] — no arg cycles pi's levels.
        "thinking" => {
            let Ok(pi) = pi_for().await else {
                return Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": "no pi agent" }))).into_response());
            };
            let resp = if arg.is_empty() {
                pi.request(json!({ "type": "cycle_thinking_level" })).await
            } else {
                pi.request(json!({ "type": "set_thinking_level", "level": arg })).await
            };
            match resp {
                Ok(r) if r.success => {
                    let level = pi
                        .request(json!({ "type": "get_state" }))
                        .await
                        .ok()
                        .filter(|s| s.success)
                        .and_then(|s| s.data.get("thinkingLevel").and_then(|t| t.as_str()).map(str::to_owned))
                        .unwrap_or_else(|| if arg.is_empty() { "cycled".into() } else { arg.clone() });
                    session.set_thinking_level(if level == "cycled" { None } else { Some(level.clone()) });
                    notice(format!("Thinking level: {level}"));
                    Some((StatusCode::OK, Json(json!({}))).into_response())
                }
                Ok(r) => {
                    notice(format!("thinking 被拒绝: {}", r.error.unwrap_or_else(|| "model 不支持".into())));
                    Some((StatusCode::BAD_REQUEST, Json(json!({}))).into_response())
                }
                Err(e) => Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response()),
            }
        }
        // /auto-compact on|off — no arg toggles via get_state.autoCompactionEnabled.
        "auto-compact" => {
            let Ok(pi) = pi_for().await else {
                return Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": "no pi agent" }))).into_response());
            };
            let current = pi
                .request(json!({ "type": "get_state" }))
                .await
                .ok()
                .filter(|s| s.success)
                .and_then(|s| s.data.get("autoCompactionEnabled").and_then(|t| t.as_bool()));
            let enable = match arg.as_str() {
                "on" => true,
                "off" => false,
                "" => !current.unwrap_or(true),
                _ => {
                    notice("用法: /auto-compact on|off".into());
                    return Some((StatusCode::OK, Json(json!({}))).into_response());
                }
            };
            match pi.request(json!({ "type": "set_auto_compaction", "enabled": enable })).await {
                Ok(r) if r.success => {
                    notice(format!("自动压缩 {}", if enable { "开启" } else { "关闭" }));
                    Some((StatusCode::OK, Json(json!({}))).into_response())
                }
                Ok(r) => {
                    notice(format!("set_auto_compaction 被拒绝: {:?}", r.error));
                    Some((StatusCode::BAD_REQUEST, Json(json!({}))).into_response())
                }
                Err(e) => Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response()),
            }
        }
        // /auto-retry on|off — pi's get_state does not report retry state, so no-arg shows usage.
        "auto-retry" => {
            let enable = match arg.as_str() {
                "on" => true,
                "off" => false,
                _ => {
                    notice("用法: /auto-retry on|off".into());
                    return Some((StatusCode::OK, Json(json!({}))).into_response());
                }
            };
            let Ok(pi) = pi_for().await else {
                return Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": "no pi agent" }))).into_response());
            };
            match pi.request(json!({ "type": "set_auto_retry", "enabled": enable })).await {
                Ok(r) if r.success => {
                    notice(format!("自动重试 {}", if enable { "开启" } else { "关闭" }));
                    Some((StatusCode::OK, Json(json!({}))).into_response())
                }
                Ok(r) => {
                    notice(format!("set_auto_retry 被拒绝: {:?}", r.error));
                    Some((StatusCode::BAD_REQUEST, Json(json!({}))).into_response())
                }
                Err(e) => Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response()),
            }
        }
        // /steering all|one-at-a-time — no arg reports the current mode.
        "steering" | "follow-up" => {
            let Ok(pi) = pi_for().await else {
                return Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": "no pi agent" }))).into_response());
            };
            if arg.is_empty() {
                let mode = pi
                    .request(json!({ "type": "get_state" }))
                    .await
                    .ok()
                    .filter(|s| s.success)
                    .and_then(|s| {
                        let key = if name == "steering" { "steeringMode" } else { "followUpMode" };
                        s.data.get(key).and_then(|m| m.as_str()).map(str::to_owned)
                    })
                    .unwrap_or_else(|| "unknown".into());
                let label = if name == "steering" { "Steering" } else { "Follow-up" };
                notice(format!("{label} mode: {mode}"));
                return Some((StatusCode::OK, Json(json!({}))).into_response());
            }
            if arg != "all" && arg != "one-at-a-time" {
                let label = if name == "steering" { "/steering" } else { "/follow-up" };
                notice(format!("用法: {label} all|one-at-a-time"));
                return Some((StatusCode::OK, Json(json!({}))).into_response());
            }
            let cmd = if name == "steering" {
                json!({ "type": "set_steering_mode", "mode": arg })
            } else {
                json!({ "type": "set_follow_up_mode", "mode": arg })
            };
            match pi.request(cmd).await {
                Ok(r) if r.success => {
                    let label = if name == "steering" { "Steering" } else { "Follow-up" };
                    notice(format!("{label} mode: {arg}"));
                    Some((StatusCode::OK, Json(json!({}))).into_response())
                }
                Ok(r) => {
                    notice(format!("mode 被拒绝: {:?}", r.error));
                    Some((StatusCode::BAD_REQUEST, Json(json!({}))).into_response())
                }
                Err(e) => Some((StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response()),
            }
        }
        // /clear-queue — the bridge's parked inbox AND pi's internal steering/follow-up queue.
        "clear-queue" => {
            let parked = state.registry.clear_all_queued(&sid);
            let mut text = if parked > 0 {
                format!("已清除 {parked} 条排队消息")
            } else {
                "桥侧无排队消息".to_owned()
            };
            if let Some(pi) = session.pi() {
                if let Ok(r) = pi.request(json!({ "type": "clear_queue" })).await {
                    if r.success {
                        let steer = r.data.pointer("/steering").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                        let follow = r.data.pointer("/followUp").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                        if steer + follow > 0 {
                            text.push_str(&format!("；pi 侧清除 steering×{steer}、follow-up×{follow}"));
                        }
                    }
                }
            }
            notice(text);
            Some((StatusCode::OK, Json(json!({}))).into_response())
        }
        _ => None,
    }
}

/// `PATCH /api/session/{id}` — `session.update`: the desktop's rename sends `{"title": …}`.
/// Applies the title (and persists) and returns the updated SessionInfo.
pub async fn update_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    if let Some(title) = body.get("title").and_then(|v| v.as_str())
        && let Ok(mut meta) = session.meta.lock()
    {
        meta.title = title.to_owned();
    }
    state.registry.persist();
    // Keep pi's own session listing in sync (`set_session_name`): a live child gets it now;
    // a cold session stashes it for `ensure_live` to apply when the child warms.
    if let Some(title) = body.get("title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if let Some(pi) = session.pi() {
            let _ = pi.send_only(json!({ "type": "set_session_name", "name": title }));
        } else if let Ok(mut slot) = session.pending_name.lock() {
            *slot = Some(title.to_owned());
        }
    }
    let Ok(meta) = session.meta.lock().map(|m| m.clone()) else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned");
    };
    (StatusCode::OK, Json(session_json(&state, &meta))).into_response()
}

/// `GET /api/session/{id}/form` — open interactive forms (pi extension-UI dialogs).
pub async fn list_forms(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    (StatusCode::OK, Json(Value::Array(state.registry.forms.pending_for(&id)))).into_response()
}

/// `POST /api/session/{id}/form/{form}/reply` — `{"answer": {key: value}}`: maps back to the
/// pi dialog's `extension_ui_response` and unblocks the child.
pub async fn reply_form(
    State(state): State<Arc<AppState>>,
    Path((id, form)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let Some(answer) = body.get("answer") else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "form reply needs `answer`");
    };
    let Some((session_id, response)) = state.registry.forms.reply(&form, answer) else {
        return api_error(StatusCode::NOT_FOUND, "no such pending form");
    };
    if let Some(session) = state.registry.session(&session_id)
        && let Some(pi) = session.pi()
    {
        let _ = pi.send_only(response);
    }
    state.registry.hub.publish("form.replied", json!({ "sessionID": session_id, "id": form }));
    let _ = id;
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `DELETE /api/session/{id}/form/{form}` — cancel: pi gets `{cancelled: true}`. Unknown forms
/// still answer 200 + `form.cancelled` so the desktop's local copy clears (bridge restarts
/// drop the in-memory form while the desktop's dock may still show it).
pub async fn cancel_form(State(state): State<Arc<AppState>>, Path((id, form)): Path<(String, String)>) -> Response {
    match state.registry.forms.cancel(&form) {
        Some((session_id, response)) => {
            if let Some(session) = state.registry.session(&session_id)
                && let Some(pi) = session.pi()
            {
                let _ = pi.send_only(response);
            }
            state.registry.hub.publish("form.cancelled", json!({ "sessionID": session_id, "id": form }));
        }
        None => {
            state.registry.hub.publish("form.cancelled", json!({ "sessionID": id, "id": form }));
        }
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `POST /api/session/{id}/revert/stage` — `{"messageID": …}`: 桌面在边界处隐藏之后的消息。
pub async fn revert_stage(State(state): State<Arc<AppState>>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(message) = body.get("messageID").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "revert/stage needs messageID");
    };
    session.stage_revert(message);
    (StatusCode::OK, Json(json!({ "messageID": message }))).into_response()
}

/// `POST /api/session/{id}/revert/commit` — 真正截断（pi 会话文件 + mirror），并广播
/// `session.revert.committed {to}` 让桌面同步截断。
pub async fn revert_commit(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let boundary = session.revert_point();
    let Some(boundary) = boundary else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "no staged revert");
    };
    if let Err(message) = session.commit_revert(&boundary) {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, &message);
    }
    state.registry.hub.publish(
        "session.revert.committed",
        json!({ "sessionID": id, "to": boundary }),
    );
    let meta = session.meta.lock().map(|m| m.clone());
    match meta {
        Ok(meta) => (StatusCode::OK, Json(session_json(&state, &meta))).into_response(),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "session meta poisoned"),
    }
}

/// `POST /api/session/{id}/revert` — stage + commit 合并（旧式一次性回滚）。
pub async fn revert_now(State(state): State<Arc<AppState>>, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(message) = body.get("messageID").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "revert needs messageID");
    };
    session.stage_revert(message);
    revert_commit(State(state), Path(id)).await
}

/// `DELETE /api/session/{id}/revert` — 撤销 stage：不删任何数据，桌面恢复显示全部消息。
pub async fn revert_clear(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    session.clear_revert();
    (StatusCode::OK, Json(json!({}))).into_response()
}


/// `POST /api/session/{id}/compact` — `session.compact`: pi `compact` runs; its
/// `compaction_*` events translate to `session.compaction.*` on the SSE stream.
pub async fn compact_session(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Ok(pi) = session.ensure_live().await else {
        return api_error(StatusCode::BAD_GATEWAY, "could not start the pi agent");
    };
    // Fire-and-forget: compaction is an LLM run that can take minutes; its progress and result
    // stream as session.compaction.* events. (Waiting here would 502 long before it finished.)
    match pi.send_only(serde_json::json!({ "type": "compact" })) {
        Ok(()) => (StatusCode::OK, Json(json!({}))).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// `POST /api/session/{id}/model` — body `{"model": {id, providerID, variant?}}`
/// (`switch_model`, client.rs:438). This is how the desktop applies a picker choice; without
/// it every prompt runs on pi's own default.
pub async fn switch_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let Some(model) = body.get("model").filter(|m| m.is_object()) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "model switch needs `model`");
    };
    let provider = model.get("providerID").and_then(|v| v.as_str()).unwrap_or("");
    let model_id = model.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if provider.is_empty() || model_id.is_empty() {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "model needs providerID and id");
    }
    let Ok(pi) = session.ensure_live().await else {
        return api_error(StatusCode::BAD_GATEWAY, "could not start the pi agent");
    };
    // The desktop's model picker carries the effort as `model.variant` ("default" = pi's own
    // thinking level); map it to pi's `set_thinking_level` and remember it for cold restarts.
    let variant = model
        .get("variant")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let thinking = (!variant.is_empty() && variant != "default").then_some(variant.clone());
    match pi
        .request(serde_json::json!({ "type": "set_model", "provider": provider, "modelId": model_id }))
        .await
    {
        Ok(resp) if resp.success => {
            if let Some(level) = &thinking {
                match pi.request(serde_json::json!({ "type": "set_thinking_level", "level": level })).await {
                    Ok(r) if r.success => session.set_thinking_level(thinking.clone()),
                    Ok(r) => {
                        eprintln!("pi-bridge: set_thinking_level({level}) rejected: {:?}", r.error);
                        session.set_thinking_level(None);
                    }
                    Err(e) => eprintln!("pi-bridge: set_thinking_level({level}) failed: {e}"),
                }
            } else {
                session.set_thinking_level(None);
            }
            session.set_model(provider, model_id);
            state.registry.persist();
            // `apply_selected` routes by `data.sessionID` — without it the desktop never
            // updates the session's model and the composer falls back to the previous one.
            // (top-level `id` is copied into `data.eventID` by the client's `event_line`,
            // which is what the notice renderer dedups on.)
            let event_id = format!("evt_{}", uuid::Uuid::new_v4().simple());
            let mut model_ref = json!({ "id": model_id, "providerID": provider });
            if let Some(level) = &thinking {
                model_ref["variant"] = json!(level);
            }
            state.registry.hub.publish_with_id(
                "session.model.selected",
                json!({
                    "sessionID": id,
                    "model": model_ref,
                }),
                event_id,
            );
            (StatusCode::OK, Json(json!({}))).into_response()
        }
        Ok(resp) => api_error(
            StatusCode::BAD_REQUEST,
            format!("pi rejected set_model: {}", resp.error.unwrap_or_else(|| "unknown".into())),
        ),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// `POST /api/session/{id}/agent` — body `{"agent": …}`. pi has no agent concept; accepted and
/// recorded so the session page shows what the toolbar picked.
pub async fn switch_agent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    if let Some(agent) = body.get("agent").and_then(|v| v.as_str())
        && let Ok(mut meta) = session.meta.lock()
    {
        meta.agent = agent.to_owned();
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `POST /api/session/{id}/interrupt` → pi `abort`; the aborted `agent_settled` becomes
/// `session.execution.interrupted` on the SSE stream. On a COLD session (no live child) there
/// is nothing to abort — but a dangling trailing user message (a prompt whose run died with
/// the old bridge) is what keeps the timeline showing "working": take the prompt back, like
/// opencode's stop does, so the session unsticks.
pub async fn interrupt_session(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    if session.pi().is_none() {
        // Cold: roll back a dangling prompt, if any.
        if session.take_back_dangling_prompt() {
            state.registry.hub.publish(
                "session.execution.interrupted",
                json!({ "sessionID": id, "reason": "aborted" }),
            );
        }
        return (StatusCode::OK, Json(json!({}))).into_response();
    }
    let Ok(pi) = session.ensure_live().await else {
        return api_error(StatusCode::BAD_GATEWAY, "could not start the pi agent");
    };
    match pi.request(serde_json::json!({ "type": "abort" })).await {
        Ok(_) => (StatusCode::OK, Json(json!({}))).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// The desktop's prompt attachments (`Prompt.files`): data-URL images become pi ImageContent
/// blocks, other data-URL blobs land under the tmp dir and come back as `Attached file:` lines.
/// `file://`/`media:` URIs stay the server's own business (path attachments already ride in the
/// text as `Attached file:` lines the desktop composed).
fn parse_prompt_files(state: &AppState, body: &Value) -> (Vec<Value>, Vec<Value>, Vec<String>) {
    use base64::Engine as _;
    let mut images = Vec::new();
    let mut display = Vec::new();
    let mut lines = Vec::new();
    let Some(files) = body.get("files").and_then(|f| f.as_array()) else { return (images, display, lines) };
    for file in files {
        let Some(rest) = file.get("uri").and_then(|u| u.as_str()).and_then(|u| u.strip_prefix("data:")) else { continue };
        let Some((meta, data)) = rest.split_once(',') else { continue };
        if !meta.ends_with(";base64") {
            continue;
        }
        let mime = file
            .get("mime")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .or_else(|| meta.strip_suffix(";base64").map(str::to_owned))
            .unwrap_or_else(|| "application/octet-stream".into());
        if mime.starts_with("image/") {
            images.push(json!({ "type": "image", "data": data, "mimeType": mime }));
            // The transcript mirror keeps a display copy (`model/attachment.rs parse_attachment`
            // reads `{type:"file", mime, name, data}`), or a reopened window shows a broken
            // image placeholder where the local echo had the picture.
            let name = file.get("name").and_then(|n| n.as_str()).unwrap_or("image");
            display.push(json!({ "type": "file", "mime": mime, "name": name, "data": data }));
            continue;
        }
        let name = file.get("name").and_then(|n| n.as_str()).unwrap_or("file");
        let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else { continue };
        let dir = state.tmp_dir.join("attachments");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{}-{safe}", crate::session::new_id_pub("att")));
        if std::fs::write(&path, bytes).is_ok() {
            lines.push(format!("Attached file: {}", path.display()));
        }
    }
    (images, display, lines)
}

/// `GET /api/session/{id}/inbox` — parked prompts (`Inbox::replace` reads `{id, type, payload,
/// delivery}` rows; only user items, `parse_inbox_item`).
pub async fn get_inbox(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    let rows: Vec<Value> = session
        .inbox
        .lock()
        .map(|inbox| {
            inbox
                .iter()
                .map(|q| json!({ "id": q.id, "type": "user", "payload": { "text": q.text }, "delivery": "queue" }))
                .collect()
        })
        .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "data": rows }))).into_response()
}

/// `DELETE /api/session/{id}/inbox/{item}` — drop a parked prompt. Idempotent: cancelling an
/// already-gone item still succeeds, so a retry never reports a failure for done work.
pub async fn cancel_inbox_item(State(state): State<Arc<AppState>>, Path((id, item)): Path<(String, String)>) -> Response {
    if state.registry.session(&id).is_none() {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    }
    state.registry.cancel_queued(&id, &item);
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `PATCH /api/session/{id}/inbox/{item} {delivery}` — the queue↔steer toggle. Switching to
/// `steer` delivers the prompt into the running turn now (pi's steering queue); the item
/// leaves the inbox (`delivery.changed` then `delivered`, and the user bubble lands).
pub async fn patch_inbox_item(
    State(state): State<Arc<AppState>>,
    Path((id, item)): Path<(String, String)>,
    body: Json<Value>,
) -> Response {
    let Some(session) = state.registry.session(&id) else {
        return api_error(StatusCode::NOT_FOUND, "no such session");
    };
    match body.get("delivery").and_then(|d| d.as_str()) {
        Some("queue") => (StatusCode::OK, Json(json!({}))).into_response(), // already queued
        Some("steer") => {
            let queued = session.inbox.lock().ok().and_then(|mut inbox| {
                let at = inbox.iter().position(|q| q.id == item)?;
                Some(inbox.remove(at))
            });
            let Some(queued) = queued else {
                return api_error(StatusCode::NOT_FOUND, "no such inbox item");
            };
            state.registry.persist_inboxes();
            state.registry.hub.publish("session.inbox.delivery.changed", json!({ "sessionID": id, "inboxID": item, "delivery": "steer" }));
            state.registry.hub.publish("session.inbox.delivered", json!({ "sessionID": id, "inboxID": item }));
            let display: Vec<Value> = queued.images.iter().map(|img| {
                let mime = img.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png");
                json!({ "type": "file", "mime": mime, "name": "image", "data": img.get("data").cloned().unwrap_or(Value::Null) })
            }).collect();
            if session.push_user_message_with_files(&queued.id, &queued.text, &display) {
                state.registry.hub.publish("session.user.message", json!({
                    "sessionID": id, "messageID": queued.id, "text": queued.text, "time": { "created": session.created_ms() },
                }));
            }
            // Steer into the running turn (or start one when it just ended).
            match session.ensure_live().await {
                Ok(pi) => {
                    let resp = pi
                        .request(serde_json::json!({ "type": "prompt", "message": queued.text, "streamingBehavior": "steer" }))
                        .await;
                    match resp {
                        Ok(r) if r.success => (StatusCode::OK, Json(json!({}))).into_response(),
                        Ok(r) if r.error.as_deref().map(|e| e.contains("already processing")).unwrap_or(false) => {
                            // Not running after all: send as a fresh prompt.
                            match pi.request_with_timeout(serde_json::json!({ "type": "prompt", "message": queued.text }), std::time::Duration::from_secs(60)).await {
                                Ok(r2) if r2.success => (StatusCode::OK, Json(json!({}))).into_response(),
                                other => api_error(StatusCode::BAD_GATEWAY, format!("pi rejected the prompt: {other:?}")),
                            }
                        }
                        Ok(r) => api_error(StatusCode::BAD_GATEWAY, format!("pi rejected the steer: {:?}", r.error)),
                        Err(e) => api_error(StatusCode::BAD_GATEWAY, e),
                    }
                }
                Err(e) => api_error(StatusCode::BAD_GATEWAY, e),
            }
        }
        _ => api_error(StatusCode::UNPROCESSABLE_ENTITY, "delivery must be `queue` or `steer`"),
    }
}

/// `SessionInfo::parse` shape.
fn session_json(state: &AppState, meta: &SessionMeta) -> Value {
    // `SessionInfo.model` parses via `ModelRef::parse`: keys are `id`/`providerID`/`variant`
    // (NOT `modelID` — that key made every session report no model, so the composer fell back
    // to the configured default instead of the session's last-used one).
    let model = meta
        .model
        .as_ref()
        .map(|(provider, id)| json!({ "id": id, "providerID": provider, "variant": "" }))
        .unwrap_or(Value::Null);
    json!({
        "id": meta.id,
        // `SessionInfo.parent` (`parse.rs:20`): set for subagent virtual sessions, null for roots.
        "parentID": meta.parent,
        "projectID": state.projects.resolve(&meta.directory).id,
        "title": meta.title,
        "location": { "directory": meta.directory },
        "agent": meta.agent,
        "model": model,
        "cost": session_cost(state, &meta.id),
        "revert": meta.revert_point.as_ref().map(|m| json!({ "messageID": m })).unwrap_or(Value::Null),
        "time": {
            "created": meta.created_ms,
            "updated": state
                .registry
                .session(&meta.id)
                .map(|s| s.updated_ms.load(std::sync::atomic::Ordering::Relaxed).max(meta.created_ms))
                .unwrap_or(meta.created_ms),
            "idle": meta.created_ms,
        },
    })
}

/// The session's running cost total (from its accumulated step usages).
fn session_cost(state: &AppState, id: &str) -> f64 {
    state
        .registry
        .session(id)
        .and_then(|s| s.cost.lock().ok().map(|c| *c))
        .unwrap_or(0.0)
}

fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}
