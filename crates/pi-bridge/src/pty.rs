//! Persistent PTYs: the desktop's terminal panel (`/api/experimental/persistent-pty`).
//!
//! The bridge owns the shells (portable-pty), keeps each terminal's full output history
//! (`head: 0`, so attachments replay from byte 0 and no VT checkpoint is needed), and speaks
//! the desktop's WebSocket protocol (`crates/terminal/src/persistent_pty.rs`):
//!
//! - server → client: text `attached`/`replay_complete`/`resized`/`controller_changed`/
//!   `title_changed`/`exited`, binary = raw output bytes, close 4404 = terminal gone;
//! - client → server: binary `[0x01][cols be][rows be][data]` (type + take control) or
//!   `[0x00][cols][rows]` (resize only).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use serde_json::{json, Value};
use tokio::sync::broadcast;

/// Output history cap per terminal (2 MiB, like the server's raw buffer).
const OUTPUT_CAP: usize = 2 << 20;

/// The platform's default shell when `$SHELL` is unset and none is requested.
fn default_shell() -> String {
    #[cfg(windows)]
    {
        // ConPTY hosts cmd or PowerShell; prefer PowerShell when present.
        if std::path::Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe").exists() {
            return "powershell.exe".to_string();
        }
        "cmd.exe".to_string()
    }
    #[cfg(target_os = "macos")]
    {
        // macOS's default shell since Catalina; bash is the fallback.
        if std::path::Path::new("/bin/zsh").exists() {
            return "/bin/zsh".to_string();
        }
        "/bin/bash".to_string()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "/bin/bash".to_string()
    }
}

/// Strips zsh's PROMPT_SP end-of-line mark (a reverse-video `%`) from the output stream.
///
/// zsh prints `%` + fill spaces + `\r \r` before each prompt; a terminal with deferred
/// (pending) wrap overwrites the `%`, but the desktop's ghostty-vt wraps eagerly, leaving the
/// `%` on its own line before every prompt. Removing just the mark byte renders identically to
/// the overwritten case. Chunk-boundary safe via a small carry.
#[derive(Default)]
struct PromptSpStripper {
    carry: Vec<u8>,
}

impl PromptSpStripper {
    const MARK: &'static [u8] = b"\x1b[7m%\x1b[27m";
    const REPLACEMENT: &'static [u8] = b"\x1b[7m\x1b[27m";

    fn process(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(data.len());
        let mut i = 0;
        while i < data.len() {
            let rest = &data[i..];
            if rest.starts_with(Self::MARK) {
                out.extend_from_slice(Self::REPLACEMENT);
                i += Self::MARK.len();
            } else if rest.len() < Self::MARK.len() && Self::MARK.starts_with(rest) {
                // A possible mark prefix split across chunks: hold it for the next one.
                self.carry = rest.to_vec();
                break;
            } else {
                out.push(data[i]);
                i += 1;
            }
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PtyStatus {
    Running,
    Exited(Option<i32>),
}

#[derive(Clone, Debug)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited(Option<i32>),
}

pub struct Pty {
    pub id: String,
    pub session_id: String,
    pub cwd: String,
    pub command: String,
    title: Mutex<String>,
    user_title: Mutex<Option<String>>,
    size: Mutex<(u16, u16)>,
    status: Mutex<PtyStatus>,
    output: Mutex<Vec<u8>>,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn portable_pty::Child + Send>>,
    /// Server-side screen model: answers the shell's terminal queries (DSR cursor position —
    /// zsh's PROMPT_SP prints a stray `%` when no terminal answers) like the official server's
    /// emulator does. The desktop's own emulator responses are discarded by its worker.
    screen: Mutex<vt100::Parser>,
    events: broadcast::Sender<PtyEvent>,
}

/// Shared cell; cloned per handler without cloning the registry.
#[derive(Clone)]
pub struct PtyManager {
    inner: Arc<PtyManagerInner>,
}

struct PtyManagerInner {
    ptys: Mutex<HashMap<String, Arc<Pty>>>,
    /// Single-use connect tickets: ticket → pty id.
    tickets: Mutex<HashMap<String, String>>,
    seq: AtomicU64,
}

impl Default for PtyManager {
    fn default() -> Self {
        PtyManager {
            inner: Arc::new(PtyManagerInner {
                ptys: Mutex::new(HashMap::new()),
                tickets: Mutex::new(HashMap::new()),
                seq: AtomicU64::new(1),
            }),
        }
    }
}

impl PtyManager {
    /// Spawns the user's shell (or `command`) in `cwd` for `session_id`.
    #[allow(clippy::too_many_arguments)] // one argument per TerminalCreate field
    pub fn create(
        &self,
        session_id: &str,
        title: Option<&str>,
        cwd: Option<&str>,
        command: Option<&str>,
        args: &[String],
        env: &HashMap<String, String>,
        size: (u16, u16),
    ) -> Result<Arc<Pty>, String> {
        let cwd = cwd
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| "/".into()));
        let shell = command
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .or_else(|| std::env::var("SHELL").ok())
            .unwrap_or_else(default_shell);
        let mut cmd = CommandBuilder::new(&shell);
        for a in args {
            cmd.arg(a);
        }
        cmd.cwd(&cwd);
        for (k, v) in env {
            cmd.env(k, v);
        }
        #[cfg(unix)]
        cmd.env("TERM", "xterm-256color");

        let system = NativePtySystem::default();
        let pair = system
            .openpty(PtySize { rows: size.1, cols: size.0, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| format!("openpty: {e}"))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn {shell}: {e}"))?;
        let mut reader = pair.master.try_clone_reader().map_err(|e| format!("pty reader: {e}"))?;
        let writer = pair.master.take_writer().map_err(|e| format!("pty writer: {e}"))?;
        drop(pair.slave);

        let id = format!("pty_{}{}", std::process::id(), self.inner.seq.fetch_add(1, Ordering::Relaxed));
        let (events, _) = broadcast::channel(256);
        let pty = Arc::new(Pty {
            id: id.clone(),
            session_id: session_id.to_owned(),
            cwd: cwd.clone(),
            command: shell.clone(),
            title: Mutex::new(title.filter(|t| !t.is_empty()).unwrap_or(&shell).to_owned()),
            user_title: Mutex::new(title.filter(|t| !t.is_empty()).map(str::to_owned)),
            size: Mutex::new(size),
            status: Mutex::new(PtyStatus::Running),
            output: Mutex::new(Vec::new()),
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            child: Mutex::new(child),
            screen: Mutex::new(vt100::Parser::new(size.1, size.0, 0)),
            events: events.clone(),
        });

        // Reader thread: output → history + subscribers; EOF → exited.
        let weak = Arc::downgrade(&pty);
        let mut stripper = PromptSpStripper::default();
        std::thread::Builder::new()
            .name(format!("pty-read-{id}"))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let Some(pty) = weak.upgrade() else { break };
                            let chunk = stripper.process(&buf[..n]);
                            if chunk.is_empty() {
                                continue;
                            }
                            if let Ok(mut out) = pty.output.lock() {
                                out.extend_from_slice(&chunk);
                                if out.len() > OUTPUT_CAP {
                                    let drop = out.len() - OUTPUT_CAP;
                                    out.drain(..drop);
                                }
                            }
                            pty.answer_queries(&chunk);
                            let _ = pty.events.send(PtyEvent::Output(chunk));
                        }
                        Err(_) => break,
                    }
                }
                if let Some(pty) = weak.upgrade() {
                    // Reap the child for its exit code.
                    let code = pty
                        .child
                        .lock()
                        .ok()
                        .and_then(|mut c| c.try_wait().ok().flatten())
                        .map(|s| s.exit_code() as i32);
                    if let Ok(mut status) = pty.status.lock() {
                        *status = PtyStatus::Exited(code);
                    }
                    let _ = pty.events.send(PtyEvent::Exited(code));
                }
            })
            .map_err(|e| format!("pty reader thread: {e}"))?;

        self.inner.ptys.lock().map_err(|_| "pty registry poisoned")?.insert(id, pty.clone());
        Ok(pty)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Pty>> {
        self.inner.ptys.lock().ok()?.get(id).cloned()
    }

    pub fn list_for(&self, session_id: &str) -> Vec<Arc<Pty>> {
        let Ok(ptys) = self.inner.ptys.lock() else { return Vec::new() };
        ptys.values().filter(|p| p.session_id == session_id).cloned().collect()
    }

    pub fn remove(&self, id: &str) -> bool {
        let pty = self.inner.ptys.lock().ok().and_then(|mut p| p.remove(id));
        match pty {
            Some(pty) => {
                // Dropping the master closes the pty; the child gets SIGHUP.
                drop(pty);
                true
            }
            None => false,
        }
    }

    /// Mints a single-use connect ticket for `id`.
    pub fn mint_ticket(&self, id: &str) -> Option<String> {
        self.get(id)?;
        let ticket = format!("tk_{}", uuid::Uuid::new_v4().simple());
        self.inner.tickets.lock().ok()?.insert(ticket.clone(), id.to_owned());
        Some(ticket)
    }

    /// Redeems a ticket (single-use): the pty id it was minted for.
    pub fn redeem_ticket(&self, ticket: &str) -> Option<String> {
        self.inner.tickets.lock().ok()?.remove(ticket)
    }
}

impl Pty {
    /// `PersistentPtyInfo` JSON (`parse_persistent_pty_info`).
    pub fn info_json(&self) -> Value {
        let (cols, rows) = self.size.lock().map(|s| *s).unwrap_or((80, 24));
        let status = self.status.lock().map(|s| *s).unwrap_or(PtyStatus::Running);
        let tail = self.output.lock().map(|o| o.len() as i64).unwrap_or(0);
        json!({
            "id": self.id,
            "sessionID": self.session_id,
            "title": self.title.lock().map(|t| t.clone()).unwrap_or_default(),
            "userTitle": self.user_title.lock().map(|t| t.clone()).unwrap_or(None),
            "cwd": self.cwd,
            "status": if status == PtyStatus::Running { "running" } else { "exited" },
            "size": { "cols": cols, "rows": rows },
            "output": { "tail": tail, "head": 0 },
            "command": self.command,
        })
    }

    pub fn output_from(&self, cursor: usize) -> Vec<u8> {
        self.output.lock().map(|o| o.get(cursor.min(o.len())..).unwrap_or(&[]).to_vec()).unwrap_or_default()
    }

    pub fn write_input(&self, data: &[u8]) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(data);
            let _ = w.flush();
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 {
            return;
        }
        if let Ok(mut size) = self.size.lock() {
            if *size == (cols, rows) {
                return;
            }
            *size = (cols, rows);
        }
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        }
        if let Ok(mut screen) = self.screen.lock() {
            screen.screen_mut().set_size(rows, cols);
        }
    }

    pub fn set_title(&self, title: Option<&str>) {
        if let Ok(mut user) = self.user_title.lock() {
            *user = title.filter(|t| !t.is_empty()).map(str::to_owned);
        }
        if let Some(t) = title.filter(|t| !t.is_empty())
            && let Ok(mut cur) = self.title.lock()
        {
            *cur = t.to_owned();
        }
        let _ = self.events.send(PtyEvent::Output(Vec::new())); // nudge: title_changed is sent by the WS loop
    }

    pub fn status(&self) -> PtyStatus {
        self.status.lock().map(|s| *s).unwrap_or(PtyStatus::Running)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PtyEvent> {
        self.events.subscribe()
    }

    pub fn title(&self) -> String {
        self.title.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Feeds output to the server-side screen and answers terminal queries in it. Today:
    /// DSR cursor position (`\x1b[6n` → `\x1b[{row};{col}R`), which zsh's PROMPT_SP needs —
    /// unanswered, zsh prints a reverse-video `%` before every prompt.
    fn answer_queries(&self, chunk: &[u8]) {
        const DSR: &[u8] = b"\x1b[6n";
        if !chunk.windows(DSR.len()).any(|w| w == DSR) {
            if let Ok(mut screen) = self.screen.lock() {
                screen.process(chunk);
            }
            return;
        }
        let mut responses = Vec::new();
        {
            let Ok(mut screen) = self.screen.lock() else { return };
            // Answer at each query's position: process the output up to it, then report.
            let mut rest = chunk;
            while let Some(pos) = rest.windows(DSR.len()).position(|w| w == DSR) {
                screen.process(&rest[..pos]);
                let (row, col) = screen.screen().cursor_position();
                responses.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
                rest = &rest[pos + DSR.len()..];
            }
            screen.process(rest);
        }
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(&responses);
            let _ = w.flush();
        }
    }
}
