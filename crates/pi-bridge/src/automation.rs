//! Automations: scheduled prompts and shell commands (`docs/automation-mapping.md`).
//!
//! The official server keeps automations in sql and fires them from `packages/core`; pi has no
//! scheduler, so the bridge self-hosts one: `automations.json` in the session dir + a 30 s tick
//! (`AutomationHub::tick`, spawned in `main`). Creation flows through the injected
//! `pi-bridge-automation.js` extension (the model calls its `automation` tool →
//! `POST /internal/automation`) or directly through `POST /api/experimental/automation`; the
//! desktop only polls the list and pauses/resumes/deletes (`surfaces/automations`, no SSE).
//!
//! Wire shapes mirror `opencode-kit/src/model/automation.rs` exactly. Unsupported by pi, refused
//! at creation with 422: `event` triggers (no MCP event push) and `code` actions (no Code Mode).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::TimeZone as _;
use serde_json::{json, Value};

use crate::session::{new_id_pub, Registry};

/// A fired prompt more than this late (bridge was down) fires once as `late` (At) or skips to
/// the next occurrence (Every/Cron); within it, it just fires.
const LATE_GRACE_MS: i64 = 5 * 60 * 1000;
/// `lastOutput` keeps at most this much of a run's output.
const OUTPUT_CLIP: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Paused,
    Done,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Automation {
    pub id: String,
    pub name: String,
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub project_id: String,
    /// Wire shapes (`{type:"at"|"every"|"cron", …}` / `{type:"prompt"|"shell", …}`), kept as
    /// given and echoed back to the desktop verbatim.
    pub trigger: Value,
    pub action: Value,
    pub tz: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due_at: Option<i64>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl Automation {
    /// `AutomationInfo` (`opencode-kit/src/model/automation.rs parse_automation`).
    pub fn info_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "projectID": self.project_id,
            "sessionID": self.session_id,
            "directory": self.directory,
            "trigger": self.trigger,
            "tz": self.tz,
            "action": self.action,
            "expires": self.expires,
            "status": match self.status { Status::Active => "active", Status::Paused => "paused", Status::Done => "done" },
            "nextDueAt": self.next_due_at,
            "runCount": self.run_count,
            "lastRunAt": self.last_run_at,
            "lastOutcome": self.last_outcome,
            "lastOutput": self.last_output,
            "time": { "created": self.created_ms, "updated": self.updated_ms },
        })
    }
}

/// `"30s" | "15m" | "2h" | "1d"` (and bare seconds) → milliseconds.
pub fn parse_every(text: &str) -> Option<i64> {
    let text = text.trim();
    let (num, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(text.len()));
    let n: i64 = num.trim().parse().ok()?;
    if n <= 0 {
        return None;
    }
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" => 1000,
        "m" | "min" | "mins" => 60_000,
        "h" | "hr" | "hrs" => 3_600_000,
        "d" | "day" | "days" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(factor)
}

fn tz_of(name: &str) -> chrono_tz::Tz {
    name.parse().unwrap_or(chrono_tz::UTC)
}

/// `at` as epoch ms: RFC 3339, or a naive `YYYY-MM-DD[T ]HH:MM[:SS]` read in `tz`.
pub fn parse_at(text: &str, tz: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S"))
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M"))
        .ok()?;
    tz_of(tz).from_local_datetime(&naive).earliest().map(|dt| dt.timestamp_millis())
}

/// The next cron occurrence after `after_ms`, in `tz`. Five-field expressions (the common
/// form) get a leading `0` seconds field for the `cron` crate.
pub fn cron_next(expr: &str, tz: &str, after_ms: i64) -> Option<i64> {
    let expr = expr.trim();
    let with_seconds = if expr.split_whitespace().count() == 5 { format!("0 {expr}") } else { expr.to_owned() };
    let schedule: cron::Schedule = with_seconds.parse().ok()?;
    let after = chrono::DateTime::from_timestamp_millis(after_ms)?.with_timezone(&tz_of(tz));
    schedule.after(&after).next().map(|dt| dt.timestamp_millis())
}

/// The next due time after `after_ms` for a trigger, or None when it has none left (a fired
/// `at`). Validates the trigger on creation too (`Err` = a 422 with the reason).
pub fn next_due(trigger: &Value, tz: &str, after_ms: i64) -> Result<Option<i64>, String> {
    match trigger.get("type").and_then(|t| t.as_str()) {
        Some("at") => {
            let at = trigger.get("at").and_then(|a| a.as_str()).ok_or("trigger.at is required")?;
            let ms = parse_at(at, trigger.get("tz").and_then(|t| t.as_str()).unwrap_or(tz))
                .ok_or_else(|| format!("unreadable trigger.at {at:?} (want RFC 3339 or YYYY-MM-DD HH:MM)"))?;
            Ok((ms > after_ms).then_some(ms).or(Some(ms))) // a past `at` fires once, late
        }
        Some("every") => {
            let every = trigger.get("every").and_then(|a| a.as_str()).ok_or("trigger.every is required")?;
            let ms = parse_every(every).ok_or_else(|| format!("unreadable trigger.every {every:?} (want 30s/15m/2h/1d)"))?;
            Ok(Some(after_ms + ms))
        }
        Some("cron") => {
            let expr = trigger.get("cron").and_then(|a| a.as_str()).ok_or("trigger.cron is required")?;
            let zone = trigger.get("tz").and_then(|t| t.as_str()).unwrap_or(tz);
            cron_next(expr, zone, after_ms)
                .map(Some)
                .ok_or_else(|| format!("unreadable trigger.cron {expr:?}"))
        }
        Some("event") => Err("event triggers need MCP event push, which pi has no equivalent of".into()),
        other => Err(format!("unknown trigger type {other:?}")),
    }
}

/// Validates the action, returning a refusal reason for the 422.
pub fn check_action(action: &Value) -> Result<(), String> {
    match action.get("type").and_then(|t| t.as_str()) {
        Some("prompt") => {
            if action.get("prompt").and_then(|p| p.as_str()).is_none_or(str::is_empty) {
                return Err("action.prompt is required".into());
            }
            match action.pointer("/to/session").and_then(|s| s.as_str()).or_else(|| action.pointer("/to/subagent").and_then(|s| s.as_str())) {
                Some(_) => Ok(()),
                None => Err("action.to needs {session: id} or {subagent: agent}".into()),
            }
        }
        Some("shell") => {
            if action.get("command").and_then(|c| c.as_str()).is_none_or(str::is_empty) {
                return Err("action.command is required".into());
            }
            Ok(())
        }
        Some("code") => Err("code actions need Code Mode, which pi has no equivalent of; use a shell or prompt action".into()),
        other => Err(format!("unknown action type {other:?}")),
    }
}

#[derive(Clone)]
pub struct AutomationHub {
    inner: Arc<Mutex<Vec<Automation>>>,
    file: PathBuf,
}

impl AutomationHub {
    pub fn load(session_dir: &std::path::Path) -> Self {
        let file = session_dir.join("automations.json");
        let items = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<Automation>>(&text).ok())
            .unwrap_or_default();
        AutomationHub { inner: Arc::new(Mutex::new(items)), file }
    }

    fn persist(&self) {
        if let Ok(items) = self.inner.lock()
            && let Ok(body) = serde_json::to_string_pretty(&*items)
        {
            let _ = std::fs::write(&self.file, body);
        }
    }

    pub fn list(&self, directory: Option<&str>, session: Option<&str>) -> Vec<Value> {
        let Ok(items) = self.inner.lock() else { return Vec::new() };
        items
            .iter()
            .filter(|a| directory.is_none_or(|d| a.directory == d))
            .filter(|a| session.is_none_or(|s| a.session_id.as_deref() == Some(s)))
            .map(Automation::info_json)
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.inner.lock().ok()?.iter().find(|a| a.id == id).map(Automation::info_json)
    }

    /// Creates an automation; `Err` is the 422 reason.
    #[allow(clippy::too_many_arguments)] // mirrors the REST body field-for-field
    pub fn create(
        &self,
        name: &str,
        directory: &str,
        session_id: Option<String>,
        project_id: String,
        trigger: Value,
        action: Value,
        expires: Option<i64>,
    ) -> Result<Value, String> {
        if name.trim().is_empty() {
            return Err("name is required".into());
        }
        check_action(&action)?;
        let tz = trigger.get("tz").and_then(|t| t.as_str()).unwrap_or("UTC").to_owned();
        let now = crate::session::now_ms_pub();
        let next = next_due(&trigger, &tz, now)?;
        let automation = Automation {
            id: new_id_pub("auto_"),
            name: name.trim().to_owned(),
            directory: directory.to_owned(),
            session_id,
            project_id,
            trigger,
            action,
            tz,
            expires,
            status: Status::Active,
            next_due_at: next,
            run_count: 0,
            last_run_at: None,
            last_outcome: None,
            last_output: None,
            created_ms: now,
            updated_ms: now,
        };
        let info = automation.info_json();
        self.inner.lock().map_err(|_| "automations poisoned")?.push(automation);
        self.persist();
        Ok(info)
    }

    pub fn set_status(&self, id: &str, status: Status) -> Option<Value> {
        let mut items = self.inner.lock().ok()?;
        let automation = items.iter_mut().find(|a| a.id == id)?;
        automation.status = status;
        if status == Status::Active {
            // Resuming recomputes from now: a paused schedule doesn't fire its backlog.
            automation.next_due_at = next_due(&automation.trigger, &automation.tz, crate::session::now_ms_pub()).ok().flatten();
        }
        automation.updated_ms = crate::session::now_ms_pub();
        let info = automation.info_json();
        drop(items);
        self.persist();
        Some(info)
    }

    pub fn delete(&self, id: &str) -> bool {
        let removed = self.inner.lock().map(|mut items| {
            let before = items.len();
            items.retain(|a| a.id != id);
            items.len() != before
        }).unwrap_or(false);
        if removed {
            self.persist();
        }
        removed
    }

    /// One scheduler pass: expire, fire what's due, reschedule. Called every 30 s from `main`.
    pub fn tick(&self, registry: &Arc<Registry>) {
        let now = crate::session::now_ms_pub();
        let due: Vec<Automation> = {
            let Ok(mut items) = self.inner.lock() else { return };
            let mut due = Vec::new();
            for a in items.iter_mut() {
                if a.status != Status::Active {
                    continue;
                }
                if a.expires.is_some_and(|e| e < now) {
                    a.status = Status::Done;
                    a.last_outcome = Some("expired".into());
                    a.updated_ms = now;
                    continue;
                }
                if a.next_due_at.is_some_and(|due_at| due_at <= now) {
                    due.push(a.clone());
                }
            }
            due
        };
        let any = !due.is_empty();
        for automation in due {
            self.fire(registry, &automation, now);
        }
        if any {
            self.persist();
        }
    }

    fn settle(&self, id: &str, now: i64, outcome: &str, output: Option<String>, next: Option<i64>, done: bool) {
        if let Ok(mut items) = self.inner.lock()
            && let Some(a) = items.iter_mut().find(|a| a.id == id)
        {
            a.run_count += 1;
            a.last_run_at = Some(now);
            a.last_outcome = Some(outcome.to_owned());
            a.last_output = output.map(|o| o.chars().take(OUTPUT_CLIP).collect());
            a.updated_ms = now;
            if done {
                a.status = Status::Done;
                a.next_due_at = None;
            } else {
                a.next_due_at = next;
            }
        }
        self.persist();
    }

    fn fire(&self, registry: &Arc<Registry>, automation: &Automation, now: i64) {
        let late_by = now - automation.next_due_at.unwrap_or(now);
        let is_one_shot = automation.trigger.get("type").and_then(|t| t.as_str()) == Some("at");
        // Missed while the bridge was down: an interval/cron just moves on; an `at` still runs.
        if late_by > LATE_GRACE_MS && !is_one_shot {
            let next = next_due(&automation.trigger, &automation.tz, now).ok().flatten();
            self.settle(&automation.id, now, "skipped", None, next, false);
            return;
        }
        let outcome = if late_by > LATE_GRACE_MS { "late" } else { "fired" };
        let next = if is_one_shot { None } else { next_due(&automation.trigger, &automation.tz, now).ok().flatten() };
        match automation.action.get("type").and_then(|t| t.as_str()) {
            Some("prompt") => {
                let prompt = automation.action.get("prompt").and_then(|p| p.as_str()).unwrap_or("").to_owned();
                let target_session = automation.action.pointer("/to/session").and_then(|s| s.as_str()).map(str::to_owned);
                let subagent = automation.action.pointer("/to/subagent").and_then(|s| s.as_str()).map(str::to_owned);
                // A prompt to a named session parks in its inbox when a turn runs (delivered on
                // settle); a subagent target gets a fresh session in the automation's directory.
                let sid = match (target_session, subagent) {
                    (Some(sid), _) => Some(sid),
                    (None, Some(agent)) => registry
                        .create_session(None, &automation.directory, &agent)
                        .ok()
                        .and_then(|s| s.meta.lock().ok().map(|m| m.id.clone())),
                    (None, None) => automation.session_id.clone(),
                };
                match sid {
                    Some(sid) => {
                        registry.queue_prompt(&sid, crate::session::QueuedPrompt {
                            id: crate::session::message_id_at(crate::session::now_ms_pub()),
                            text: prompt,
                            model: None,
                            images: Vec::new(),
                        });
                        if registry.session(&sid).is_some_and(|s| !s.is_running()) {
                            registry.deliver_next_queued(&sid);
                        }
                        self.settle(&automation.id, now, outcome, None, next, is_one_shot);
                    }
                    None => self.settle(&automation.id, now, "failed", Some("target session not found".into()), next, is_one_shot),
                }
            }
            Some("shell") => {
                let command = automation.action.get("command").and_then(|c| c.as_str()).unwrap_or("").to_owned();
                let hub = self.clone();
                let id = automation.id.clone();
                let directory = automation.directory.clone();
                // Reserve the next slot NOW so ticks during a long run don't fire it again;
                // the spawned task records the outcome (and re-sets the same next) when done.
                if !is_one_shot
                    && let Ok(mut items) = self.inner.lock()
                    && let Some(a) = items.iter_mut().find(|a| a.id == automation.id)
                {
                    a.next_due_at = next;
                }
                let (outcome, next) = (outcome.to_owned(), next);
                tokio::spawn(async move {
                    let run = tokio::process::Command::new("sh")
                        .arg("-c")
                        .arg(&command)
                        .current_dir(&directory)
                        .output();
                    let result = tokio::time::timeout(std::time::Duration::from_secs(600), run).await;
                    let (outcome, output) = match result {
                        Ok(Ok(out)) => {
                            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                            let err = String::from_utf8_lossy(&out.stderr);
                            if !err.is_empty() {
                                text.push_str(&err);
                            }
                            (if out.status.success() { outcome } else { "failed".to_owned() }, Some(text))
                        }
                        Ok(Err(e)) => ("failed".to_owned(), Some(format!("spawn: {e}"))),
                        Err(_) => ("failed".to_owned(), Some("timed out after 600s".into())),
                    };
                    hub.settle(&id, crate::session::now_ms_pub(), &outcome, output, next, is_one_shot);
                });
            }
            _ => self.settle(&automation.id, now, "failed", Some("unknown action".into()), next, is_one_shot),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_durations() {
        assert_eq!(parse_every("30s"), Some(30_000));
        assert_eq!(parse_every("15m"), Some(900_000));
        assert_eq!(parse_every("2h"), Some(7_200_000));
        assert_eq!(parse_every("1d"), Some(86_400_000));
        assert_eq!(parse_every("45"), Some(45_000));
        assert_eq!(parse_every("0m"), None);
        assert_eq!(parse_every("soon"), None);
    }

    #[test]
    fn at_parsing() {
        assert!(parse_at("2026-12-03T09:00:00Z", "UTC").is_some());
        assert!(parse_at("2026-12-03 09:00", "Asia/Shanghai").is_some());
        assert!(parse_at("tomorrow-ish", "UTC").is_none());
        // 09:00 in Shanghai is 01:00 UTC.
        let sh = parse_at("2026-12-03 09:00", "Asia/Shanghai").unwrap();
        let utc = parse_at("2026-12-03T01:00:00Z", "UTC").unwrap();
        assert_eq!(sh, utc);
    }

    #[test]
    fn cron_five_and_six_fields() {
        let after = parse_at("2026-12-03T00:00:00Z", "UTC").unwrap();
        let five = cron_next("0 9 * * *", "UTC", after).unwrap();
        assert_eq!(five, parse_at("2026-12-03T09:00:00Z", "UTC").unwrap());
        let six = cron_next("30 0 9 * * *", "UTC", after).unwrap();
        assert_eq!(six, parse_at("2026-12-03T09:00:30Z", "UTC").unwrap());
        assert!(cron_next("not a cron", "UTC", after).is_none());
    }

    #[test]
    fn refuses_event_and_code() {
        assert!(next_due(&json!({ "type": "event", "server": "s", "event": "e" }), "UTC", 0).is_err());
        assert!(check_action(&json!({ "type": "code", "code": "1+1" })).is_err());
        assert!(check_action(&json!({ "type": "prompt", "prompt": "hi", "to": { "subagent": "scout" } })).is_ok());
        assert!(check_action(&json!({ "type": "prompt", "prompt": "hi" })).is_err());
        assert!(check_action(&json!({ "type": "shell", "command": "ls" })).is_ok());
    }

    #[test]
    fn create_pause_resume_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pi-bridge-auto-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = AutomationHub::load(&dir);
        let info = hub
            .create("nightly", "/tmp", None, "p".into(), json!({ "type": "every", "every": "1h" }), json!({ "type": "shell", "command": "true" }), None)
            .unwrap();
        let id = info["id"].as_str().unwrap().to_owned();
        assert_eq!(info["status"], "active");
        assert!(info["nextDueAt"].as_i64().unwrap() > 0);
        assert_eq!(hub.list(Some("/tmp"), None).len(), 1);
        assert_eq!(hub.list(Some("/elsewhere"), None).len(), 0);
        assert_eq!(hub.set_status(&id, Status::Paused).unwrap()["status"], "paused");
        assert_eq!(hub.set_status(&id, Status::Active).unwrap()["status"], "active");
        // Persists across a reload.
        let reloaded = AutomationHub::load(&dir);
        assert_eq!(reloaded.list(None, None).len(), 1);
        assert!(reloaded.delete(&id));
        assert!(!reloaded.delete(&id));
        // A bad trigger is a creation error, not a stored dud.
        assert!(hub.create("x", "/tmp", None, "p".into(), json!({ "type": "cron", "cron": "nope" }), json!({ "type": "shell", "command": "true" }), None).is_err());
    }
}
