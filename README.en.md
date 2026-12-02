<p align="center">
  <img src="docs/assets/logo.svg" alt="pi-bridge" width="72" height="72">
</p>

<h3 align="center">pi-bridge</h3>

<p align="center">
  An OpenCode Server API compatible bridge — lets the <a href="https://github.com/anomalyco/opencode-rune">opencode-rune</a> desktop drive <a href="https://github.com/badlogic/pi-mono">pi</a> as its agent engine.<br>
  Zero changes to the desktop; pi's full power: sessions, models, tools, extensions, MCP.
</p>

<p align="center">
  <a href="README.md"><img src="https://img.shields.io/badge/lang-中文-242424?style=flat-square&labelColor=161616" alt="中文" height="20"></a>
  <a href="README.en.md"><img src="https://img.shields.io/badge/lang-English-e9e9e9?style=flat-square&labelColor=161616" alt="English" height="20"></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/rust-1.99%2B-242424?style=flat-square&labelColor=161616" alt="Rust 1.99+" height="20">
  <img src="https://img.shields.io/badge/license-MIT-242424?style=flat-square&labelColor=161616" alt="License: MIT" height="20">
  <img src="https://img.shields.io/badge/engine-pi-242424?style=flat-square&labelColor=161616" alt="Engine: pi" height="20">
  <img src="https://img.shields.io/badge/desktop-opencode--rune-242424?style=flat-square&labelColor=161616" alt="Desktop: opencode-rune" height="20">
  <img src="https://img.shields.io/badge/contract%20tests-23%20passing-242424?style=flat-square&labelColor=161616" alt="Contract tests: 23 passing" height="20">
</p>

<p align="center">
  <code>opencode-rune desktop ──(OpenCode Server API)──▶ pi-bridge ──(JSONL stdio)──▶ pi --mode rpc</code>
</p>

## Why

[opencode-rune](https://github.com/anomalyco/opencode-rune) is a from-scratch Rust rewrite of OpenCode Desktop (native on Metal / DX12 / Vulkan / WebGPU, plus a browser build), but it only talks to an OpenCode Server. [pi](https://github.com/badlogic/pi-mono) is a powerful coding agent (extension system, skills, MCP, session trees) without a desktop GUI. pi-bridge translates between them:

- **The desktop stays pristine upstream** (`git diff origin/dev` is always empty) — upstream updates are pure fast-forwards, zero conflicts
- **All pi adaptation lives in the bridge** — a pi upgrade only touches the bridge's `pi_rpc` protocol layer
- **Contract tests as the gate** — if upstream changes the API surface, the bridge's checks turn red immediately

## Features

| Feature | Description |
| --- | --- |
| **Chat loop** | Streaming (reasoning / text deltas), tool calls, model / agent switching, interrupt, error propagation |
| **Session persistence** | Survives bridge restarts: registry + cold restore from pi session files, `switch_session` resumes context |
| **Permission approval** | pi's file-write / command tool calls → desktop approval cards (once / always / reject), fail-safe on timeout |
| **Interactive forms** | pi extension `ctx.ui.select / confirm / input / editor` → desktop question dock |
| **Terminal panel** | persistent-pty: desktop terminal tabs → real shells hosted by the bridge (WebSocket streaming) |
| **Image previews** | Images in pi tool results (screenshots, etc.) → desktop attachment previews |
| **Command list** | pi's extension commands / prompt templates / skills → desktop `/` palette, slash commands run directly |
| **compact / fork / revert** | Context compaction, session forking (with boundary truncation), two-phase revert (stage / commit) |
| **Model catalog** | pi's configured providers / models (`get_available_models`) → desktop model picker |
| **Multi-project** | Add a project on Home and it's resolved/registered (resolve-or-create); sessions, terminals and fs are isolated per project, each pi child runs in its project directory |
| **VCS review panel** | `/api/vcs` status / diff / branches backed by `git` in the project directory — the desktop's review panel shows real changes |
| **Cost tracking** | Session costs accumulate from pi step usages, stream live via `session.usage.updated`, and restore on cold start |
| **File browsing** | `/api/fs/{list,find,read}` with per-project-root confinement |
| **Delete sync** | Deleted sessions leave the desktop list in real time (includes a patch for an upstream Rune cache gap) |
| **Subagent sessions** | pi-subagents children (single / workflow) become desktop child sessions: running capsule, task-row jump from the parent timeline, openable transcripts (persisted, restart-safe) |
| **Queued prompts (inbox)** | `delivery:"queue"` prompts park in a visible queue while a turn runs: desktop queue UI, cancel / switch to steer, drained one per settled turn, persisted |
| **Interactive shells (!cmd)** | `!cmd` runs pi's native bash (output joins the context); running-work capsule, paged output reads, transcript shell notes, completion notices |
| **Automations** | `/automation` in a session creates scheduled prompts / shell commands (injected `automation` tool); at / every / cron triggers; busy targets queue via the inbox; desktop list with pause / resume / delete |
| **Prompt attachments** | Images ride pi's `prompt.images` and stay in the transcript (`files` on user messages) — they survive restarts and refetches |
| **Dual-backend** | The launcher runs the official `opencode serve` alongside the bridge by default: two servers coexist in the desktop, pick a backend per session |

## Quick start

### Install

```sh
# Build
cargo build --release

# Or build the Arch package (produces opencode-pi-*.pkg.tar.zst)
pkg/build.sh
sudo pacman -U pkg/*.pkg.tar.zst
```

### Launch (recommended: the one-command launcher)

Once installed, use the `opencode-pi` launcher — **it starts both the bridge and the desktop, with a bound lifecycle** (closing the desktop window makes the bridge exit too — no orphan daemon):

```sh
opencode-pi ~/your-repo    # the bridge runs in the project dir; defaults to $HOME
```

Launcher flow:

1. Competition cleanup (competing bridges; the official `opencode serve` it manages is left alone)
2. Dual-backend (default): starts the official `opencode serve` on a fixed port with a persisted password (`~/.local/state/opencode/opencode-backend.env`) — no `service.json` registration, so it never fights the bridge. `--no-opencode` (or `OPENCODE_PI_WITH_OPENCODE=0`) opts out
3. Starts the bridge and waits for `PI-BRIDGE-READY`
4. Registration check: `service.json` must point at this bridge
5. Launches the opencode-rune desktop (`OPENCODE_DESKTOP_REUSE_SERVER=1` adopts the bridge)
6. Desktop exits → the bridge exits with it (never mid-turn: running turns keep it alive)

For the second backend, add it once in the desktop: Settings › Servers › Add server → `http://127.0.0.1:4096` + the password from `opencode-backend.env`. Both backends then coexist — Home lists sessions from each and new sessions pick their backend (see [`docs/dual-backend-plan.md`](docs/dual-backend-plan.md)).

Session data lives in a persistent directory (`~/.local/state/pi-bridge/sessions/`), so closing the desktop **never loses data** — the next launch resumes everything. Bridge logs: `~/.local/state/opencode/pi-bridge.log`.

### Run the bridge alone

```sh
# Registers into OpenCode's service.json; the desktop discovers it automatically
pi-bridge --project ~/your-repo

# Dev: clean restart of the bridge + the opencode-rune desktop together
scripts/dev-restart.sh
```

The bridge's stdout prints one `PI-BRIDGE-READY {"url":…,"password":…}` line; diagnostics go to stderr.

### Autostart (optional)

Hyprland (`~/.config/hypr/hyprland.conf`):

```sh
exec-once = opencode-pi ~/your-repo
```

Or a systemd user service (auto-restart on crash):

```sh
systemctl --user enable --now pi-bridge  # generate the unit for your environment first
```

### CLI options

| Option | Description |
| --- | --- |
| `--port <N>` | Port to listen on (default OS-assigned, always 127.0.0.1) |
| `--project <DIR>` | Project directory to expose (default: current directory) |
| `--password <S>` | Fixed auth password (default: random per run) |
| `--pi-bin <PATH>` | pi binary (default `$PI_BRIDGE_PI_BIN`, else `pi` on PATH) |
| `--session-dir <DIR>` | Where pi session files live |
| `--default-model <P/M>` | Model pinned first in the picker (default: follows pi's config) |
| `--approval-extension <PATH>` | Permission approval extension (default `extension/pi-bridge-approval.js`) |
| `--safe-tools <LIST>` | Tools that never need approval (default `read,grep,glob,ls,find,todo`) |
| `--no-approval` | Disable the permission approval flow |
| `--no-register` | Skip writing `service.json` (for manual Connect in the desktop) |

## Architecture

```
┌─ opencode-rune desktop ──────┐      ┌─ pi-bridge ───────────────────┐      ┌─ pi child ────┐
│  opencode-kit client          │      │  axum HTTP + SSE + WebSocket   │      │  --mode rpc    │
│  (REST + SSE /api/event)     │─────▶│  ├─ protocol translation       │─────▶│  JSONL stdio   │
│                              │◀─────│  ├─ session registry + persist │◀─────│  one per session│
│  approval cards / forms /    │      │  ├─ permission approval        │      │  injected ext: │
│  terminal / image previews   │      │  ├─ pty hosting (portable-pty) │      │  tool_call     │
└──────────────────────────────┘      │  └─ pi_rpc layer (pi isolation)│      │  intercept →   │
                                      └────────────────────────────────┘      │  approval      │
                                                                               └────────────────┘
```

- **One pi child per session**: isolates abort / compact state; a crash never takes down other sessions. Idle children are reaped; transcripts persist in pi session files and resume losslessly.
- **Permission approval**: the bridge injects [`extension/pi-bridge-approval.js`](extension/pi-bridge-approval.js) into every pi child, intercepting `tool_call` → the bridge holds the HTTP request → SSE `permission.asked` → desktop approval → allow / deny. Safe tools (read / grep / …) skip approval; channel failure or timeout (10 min) denies by default.

## Cross-platform

The bridge (Rust) builds and runs on all three platforms:

| Platform | Build | Launcher | Notes |
| --- | --- | --- | --- |
| **Linux** | `cargo build --release` | `pkg/opencode-pi.sh` | Arch package: `pkg/build.sh` + `pacman -U` |
| **Windows** | `cargo build --release --target x86_64-pc-windows-gnu` | `pkg/opencode-pi.ps1` (PowerShell) | Default shell: PowerShell → cmd; ConPTY |
| **macOS** | `cargo build --release` (on macOS) | `pkg/opencode-pi.sh` | Default shell: zsh → bash |

The service discovery path is the same XDG-style path on every platform (`~/.local/state/opencode/service.json`), which the desktop probes everywhere. Windows cross-check: `cargo check --target x86_64-pc-windows-gnu`.

## Key contracts

The bridge's behavior is checked line-by-line against the opencode-kit client source; the contract tests ([`scripts/contract-check.py`](scripts/contract-check.py)) cover:

| Contract | Client source |
| --- | --- |
| `Authorization: Basic base64("opencode:<pw>")` | `opencode-kit/src/client.rs` |
| `/api/info`: `version` required, `paths.tmp`, `capabilities.persistentPty`, … | `servers/probe.rs ServerInfo::from_json` |
| SSE: `data: {json}` lines, first record `server.connected`, 25s read idle limit (bridge heartbeats at 10s) | `client.rs events()` / `client/streams.rs` |
| Unimplemented endpoints 404 / 405 / 501 = graceful degradation | `client/{automations,jobs,plugins}.rs` |
| `service.json` registration + adoption probe (version / pid must match) | `local_service.rs` / `sidecar/service.rs` |
| Message page `{"data":[...]}` envelope, model key `id` (not `modelID`) | `model/parse.rs` |
| Session-level model / permission / form / inbox SSE event shapes | `model/transcript.rs` / `pending.rs` |

## Upstream sync (tofu-safe)

Use the one-command sync script (it handles the in-tree PI-PATCH stash/restore and the rune pin policy):

```sh
pi-bridge/scripts/sync-upstream.sh            # merge upstream + follow its rune pin (recommended)
pi-bridge/scripts/sync-upstream.sh --pin-good # force the last verified good rev (tofu regression fallback)

# After syncing: rebuild + package
cd ../opencode-rune && cargo build --profile release-thin -p opencode-desktop --no-default-features --features knobs
cd ../pkg && ./build.sh
```

**rune tofu background**: the rune engine had a CJK glyph rendering defect (some common characters rendered as tofu boxes — rune#3085), bisected to between `8705dbea` (good) and `13a562d9` (text refactor, bad); fixed upstream by `13c24067`. We now follow the latest upstream pin (the fix is in the rev chain); if it regresses, `--pin-good` falls back to the last verified rev `8705dbea` (note: new upstream code may require newer rune features, so pinning back can fail to compile).

**In-tree PI-PATCHes** (whitelist in [`docs/pi-adaptation-plan.md`](docs/pi-adaptation-plan.md) §4.3, kept across upstream syncs):

| Patch | Why |
| --- | --- |
| `session.deleted` → `project_sessions.invalidate(&server)` | Upstream provides the invalidation API (issue #1856 adopted) but the call in the event handler is not in yet; without it a deleted session's row lingers on Home |
| `REUSE_SERVER` works in release builds | 1 line, so a packaged desktop can adopt pi-bridge instead of spawning its own server |


## Development

```sh
cargo build && cargo clippy          # build + lint (zero-warning standard)
scripts/contract-check.py --help     # contract tests
scripts/dev-restart.sh               # cleanly restart the bridge + desktop
```

Full design and milestones: [`docs/pi-adaptation-plan.md`](docs/pi-adaptation-plan.md)

## Status

- ✅ M0 connection surface / M1 chat loop + persistence / M2 permissions + compact + fork + revert + fs + model catalog + delete sync / M3 forms + pty + media + command list + multi-project + VCS review + cost tracking + subagent sessions + inbox queue + interactive shells + attachments / M4 CI + four-platform releases + automations + dual-backend launcher
- ⏸ mcp panel / session move / background: the bridge 404s and the desktop hides those UIs; automation event triggers and code actions have no pi equivalent and are refused at creation
- 23 contract tests passing, `clippy` clean

## License

[MIT](LICENSE)
