//! Interactive forms: pi's RPC extension-UI dialogs surfaced as opencode forms.
//!
//! ```text
//! pi child (extension ctx.ui.select/confirm/input/editor)
//!   → extension_ui_request on stdout (pi BLOCKS for the response)
//!   → bridge FormHub: form.created SSE → desktop question dock
//!   → POST …/form/{form}/reply {"answer": {…}} → extension_ui_response on stdin → pi unblocks
//! ```
//!
//! Shapes (`crates/opencode-kit/src/model/pending.rs parse_form` + the dock's
//! `question/mod.rs rows/answer`):
//! - select  → one `text` field with `options` (single-select rows), answer = picked value
//! - confirm → one `boolean` field (Yes/No rows), answer = bool
//! - input/editor → one `text` field with `custom: true` (free text), answer = string
//! - reply body `{"answer": {key: value}}`; cancel = DELETE → `{cancelled: true}` to pi
//!
//! pi dialogs may carry a `timeout` (ms): pi auto-resolves then, so the bridge expires the
//! desktop form at the same moment and a late answer is never sent.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Select,
    Confirm,
    Input,
}

struct PendingForm {
    session: String,
    pi_request_id: String,
    kind: Kind,
    field_key: String,
    /// The `form.created` payload, reused for `GET …/form` re-reads.
    form_json: Value,
}

/// Shared cell; cloned per handler without cloning pending state.
#[derive(Clone, Default)]
pub struct FormHub {
    inner: std::sync::Arc<Mutex<HashMap<String, PendingForm>>>,
}

impl FormHub {
    /// Registers a pi dialog request as a desktop form. Returns `(form_id, form_json)` for the
    /// `form.created` broadcast, or None for fire-and-forget methods (notify/setStatus/…).
    pub fn create(&self, session: &str, req: &Value) -> Option<(String, Value)> {
        let method = req.get("method").and_then(|m| m.as_str())?;
        let pi_request_id = req.get("id").and_then(|i| i.as_str())?.to_owned();
        let title = req.get("title").and_then(|t| t.as_str()).unwrap_or("").to_owned();
        let (kind, field) = match method {
            "select" => {
                let options: Vec<Value> = req
                    .get("options")
                    .and_then(|o| o.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|o| o.as_str())
                            .map(|o| json!({ "value": o, "label": o }))
                            .collect()
                    })
                    .unwrap_or_default();
                (Kind::Select, json!({ "key": "answer", "title": title, "type": "text", "options": options, "required": true }))
            }
            "confirm" => {
                let message = req.get("message").and_then(|m| m.as_str()).unwrap_or("");
                (Kind::Confirm, json!({ "key": "answer", "title": title, "description": message, "type": "boolean", "required": true }))
            }
            "input" | "editor" => {
                let placeholder = req.get("placeholder").and_then(|p| p.as_str()).unwrap_or("");
                (Kind::Input, json!({ "key": "answer", "title": title, "description": placeholder, "type": "text", "custom": true, "required": true }))
            }
            _ => return None,
        };
        let form_id = format!("form_{}", Uuid::new_v4().simple());
        let form_json = json!({
            "id": form_id,
            "sessionID": session,
            "fields": [field],
            "state": { "status": "pending" },
        });
        self.inner.lock().ok()?.insert(
            form_id.clone(),
            PendingForm {
                session: session.to_owned(),
                pi_request_id,
                kind,
                field_key: "answer".into(),
                form_json: form_json.clone(),
            },
        );
        Some((form_id, form_json))
    }

    /// Maps the desktop's `{"answer": {key: value}}` to the `extension_ui_response` record.
    /// Returns `(session, response)`; the form is consumed.
    pub fn reply(&self, form_id: &str, answer: &Value) -> Option<(String, Value)> {
        let pending = self.inner.lock().ok()?.remove(form_id)?;
        let value = answer.get(&pending.field_key).cloned().unwrap_or(Value::Null);
        let response = match pending.kind {
            Kind::Confirm => json!({
                "type": "extension_ui_response",
                "id": pending.pi_request_id,
                "confirmed": value.as_bool().unwrap_or(false),
            }),
            _ => json!({
                "type": "extension_ui_response",
                "id": pending.pi_request_id,
                "value": value,
            }),
        };
        Some((pending.session, response))
    }

    /// Cancels a form (desktop DELETE, or the pi-side timeout expiring). Returns
    /// `(session, response)` — the caller decides whether pi still needs the response
    /// (it doesn't after a timeout: pi already auto-resolved).
    pub fn cancel(&self, form_id: &str) -> Option<(String, Value)> {
        let pending = self.inner.lock().ok()?.remove(form_id)?;
        Some((
            pending.session,
            json!({ "type": "extension_ui_response", "id": pending.pi_request_id, "cancelled": true }),
        ))
    }

    /// Open forms for one session (`GET /api/session/{id}/form`).
    pub fn pending_for(&self, session: &str) -> Vec<Value> {
        let Ok(pending) = self.inner.lock() else { return Vec::new() };
        pending
            .values()
            .filter(|p| p.session == session)
            .map(|p| p.form_json.clone())
            .collect()
    }
}
