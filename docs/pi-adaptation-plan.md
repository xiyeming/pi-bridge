# opencode-rune → pi 适配改造方案

> 结论先行：opencode-rune 是一个**纯客户端**（桌面/Web 应用），所有 agent 能力都来自对 OpenCode Server 的 HTTP REST + SSE 调用。
> 因此最佳改造方式不是改它的代码，而是在它旁边放一个 **pi-bridge 协议桥**：对外实现 OpenCode Server API，对内驱动 `pi --mode rpc` 子进程。
> 桌面端零改动 → 可以永久无冲突地实时跟踪上游。

---

## 一、现状分析

### 1.1 opencode-rune 是什么

- OpenCode Desktop 的 Rust 重写（anomalyco/opencode-rune，基于 Rune 引擎，Metal/DX12/Vulkan/WebGPU 三端原生 + 浏览器版）。
- 四层架构：`plugins/*`（Luau 插件）→ `features/*`（功能 crate，零互相依赖）→ `crates/*`（内核/kit/runtime）→ `apps/*`（desktop/web/installer）。
- 关键 crate：
  - `crates/opencode-kit` — **OpenCode Server 客户端**（HTTP GET/POST 三个 worker 线程 + `/api/event` SSE），服务发现、配对、错误线格式；
  - `crates/opencode-servers` — 服务状态机（health / resolution / sidecar / registry）；
  - `crates/opencode-runtime` — 会话/窗口/服务器池运行时。

### 1.2 它如何连接后端（这是改造的全部锚点）

| 连接方式 | 说明 |
|---|---|
| `OPENCODE_SERVER_PASSWORD` 环境变量 | 直接指定密码 |
| `service.json` | `opencode serve --service` 写入 `{url, password}`；发现顺序：`OPENCODE_CONFIG_DIR/service.json` → `~/.config/opencode/service.json`（另含 `service-local.json`） |
| Connect link | `opencode pair` 生成 `<server>/auth/connect/<code>` 一次性配对码 |

健康检查**非常宽松**：`crates/opencode-servers/src/health.rs:366` 注释明确 —— "A server that answers `/api/info` is usable whatever version"。即 `/api/info` 能应答即视为健康，**没有硬版本门槛**。

客户端自带**端点能力探测与优雅降级**：`AutomationEndpoint::Unsupported` / `JobEndpoint::Unsupported` / `PluginEndpoint::Unsupported`（`opencode-kit/src/client/{automations,jobs,plugins}.rs`）——桥不实现的可选端点返回 404/501 即可，不会崩。

### 1.3 客户端使用的 API 契约（桥必须实现的清单）

**REST（实测自源码引用）：**

```
GET  /api/info                                  # version, pid, hostname, urls, paths.tmp, capabilities.persistentPty
GET  /api/project | /api/location | /api/location/reload
GET  /api/session?limit=…&cursor=… | ?parentID=…
GET  /api/session/active | /api/session/{id}
GET  /api/session/{id}/message?limit=…&order=…  # transcript
POST /api/session                               # 新建
POST /api/session/{id}/prompt                   # 发消息（text/attachments/mentions/model/agent）
POST /api/session/{id}/command | /shell | /agent | /model
POST /api/session/{id}/interrupt[?resume=true] | /compact | /fork | /revert | /revert/commit | /revert/stage
POST /api/session/{id}/move | /background
GET  /api/session/{id}/inbox | POST /api/session/{id}/inbox/{item}
GET  /api/session/{id}/permission | POST /api/session/{id}/permission/{request}/reply
GET  /api/session/{id}/form | POST …/form/{form}/reply   # 提问/表单交互
GET  /api/event                                 # SSE 事件流（应用主心跳）
GET  /api/config                                # provider/model/默认配置
GET  /api/fs/read | /list | /find               # 文件浏览/提及
POST /api/command?location[directory]=…         # slash 命令目录
GET/POST /api/mcp | /api/mcp/{name}/{verb}      # MCP 状态与开关
GET/POST /api/pty[/{id}] (+connect-token)       # 终端面板
     /api/experimental/persistent-pty/*         # 持久 PTY（capabilities 声明才启用）
     /api/experimental/automation/*             # 定时任务（可降级）
     /api/experimental/job/*                    # 后台作业（可降级）
     /api/plugin/* | /api/integration* | /api/experimental/media/{hash}
```

**SSE 事件分类（hub.rs 实测清单）：**

```
会话执行: session.execution.{succeeded,failed,interrupted}  session.busy/idle
流式:     session.text.{started,delta,ended}  session.reasoning.{started,delta,ended}
步进:     session.step.{started,first-token,streamed,ended,failed}  session.retry.scheduled
工具:     session.tool.{called,input.started,progress,success,failed}
压缩:     session.compaction.{started,delta,ended,failed}
模型/代理: session.model.selected  session.agent.selected
交互:     permissions  session.user.message  session.prompted  session.inbox.*
其他:     session.moved  session.revert.committed  session.instructions.updated
          session.synthetic  updated  error  file/files/messages
```

### 1.4 现有上游同步机制（已存在，人工轮次制）

- `docs/upstream-sync/ledger.{md,json}`：`anomalyco/opencode`（官方 Electron 版）→ 本仓库的**逐提交移植台账**。当前 365 行（269 have-it / 94 N-A），已进行 296 轮（"Upstream ledger round 296: official to 4c778adfa9"）。
- `scripts/upstream-sync-check.ts`：radar 脚本（bun），读 ledger、diff 上游 dev、按 workstream 分类、列未跟 PR、可输出 markdown/json 草稿。
- 特点：**人工主导、按轮次合并，不是实时**。本仓库 `origin` 即 `https://github.com/anomalyco/opencode-rune.git`（dev 分支）。

### 1.5 pi 的对外集成面（改造的另一半锚点）

| 能力 | 说明 |
|---|---|
| **RPC 模式** | `pi --mode rpc --no-session`：长驻子进程，stdin/stdout 严格 JSONL。35+ 命令（prompt/steer/follow_up/abort/new_session/get_state/get_messages/set_model/get_available_models/set_thinking_level/compact/bash/switch_session/fork/clone/get_tree/get_entries/get_commands/export_html/set_session_name/get_session_stats…），20+ 事件（agent_start/end/settled、turn_start/end、message_start/update/end、text_delta、tool_execution_start/update/end、compaction_*、auto_retry_*、bash_execution_update…） |
| **SDK** | 进程内 Node/Bun TypeScript API（`createSession`、`session.prompt()`、事件订阅） |
| **扩展系统** | `tool_call` 事件可 `{block:true, reason}` 拦截 → **与 OpenCode 的 permission 审批流天然对应**；`rpc-extension-ui.md` 提供扩展↔宿主 UI 双向通道 |
| **会话存储** | JSONL 会话树文件，默认 `~/.pi/agent/sessions/`，按工作目录分组；支持分支/fork/clone |
| **MCP** | 原生 MCP 支持（`mcp.md`） |
| **技能/模板** | `get_commands` 汇总 skills + prompt templates → 可映射 slash 命令目录 |
| **限制** | **pi 没有内置 HTTP server** → 必须有一个桥进程；RPC 单进程面向单当前 session（`switch_session` 切换） |

---

## 二、总体架构：零侵入协议桥 + 薄补丁 + 自动同步

```mermaid
graph LR
  subgraph 桌面["opencode-rune 桌面/Web（保持上游原样）"]
    UI[UI / features] --> KIT[opencode-kit 客户端]
  end
  KIT -- "OpenCode Server API<br/>REST + SSE /api/event" --> BR
  subgraph BR["pi-bridge（新增，独立于上游树）"]
    HTTP[HTTP+SSE 服务器<br/>axum/tokio] --> TRANSL[协议翻译层<br/>事件/消息/目录映射]
    TRANSL --> MGR[session 进程池<br/>每会话一个 pi 子进程]
    MGR --> EXT[注入扩展<br/>tool_call→permission]
  end
  MGR -- "JSONL stdin/stdout<br/>pi --mode rpc" --> PI1[(pi 会话A)]
  MGR --> PI2[(pi 会话B)]
  EXT -.-> PI1
  BR -- 写 service.json --> DISC["~/.config/opencode/service.json<br/>（桌面自动发现）"]
```

**三个候选方案对比：**

| 方案 | 做法 | 判定 |
|---|---|---|
| **A. 协议桥（本方案）** | 独立服务实现 OpenCode API，后端跑 pi RPC | ✅ 桌面零改动；上游同步零冲突；pi 崩溃不拖垮 UI；Rust 单二进制可与桌面一起分发 |
| B. fork 客户端（opencode-kit → pi-kit） | 在树内重写客户端直连 pi RPC | ❌ 43K 行架构强约束（arch-check.sh 守护），每次上游更新必冲突，"实时同步"不可能 |
| C. pi 包成 MCP 给 opencode | 反向集成 | ❌ 反客为主，session/model/permission/流式 UI 全部绕过 pi，无意义 |

---

## 三、pi-bridge 详细设计

### 3.1 技术选型

**推荐 Rust**（axum + tokio + portable-pty）：
- 与 opencode-rune 同工具链（`rust-toolchain.toml`），复用发布流水线，产出单一二进制；
- 通过**子进程 RPC**（JSONL）驱动 pi —— 语言无关、进程隔离，pi 崩溃只丢单会话，桥可自动重启；
- 备选：TypeScript/Bun 直接 import pi **SDK**（省一层 RPC、类型最贴合），代价是桥运行时依赖 bun、且 pi 与桥同进程隔离性差。适合快速原型，不建议生产形态。

**pi 协议层必须独立成模块**（`pi_rpc.rs` 或 `PiRpcClient`）：pi 版本升级时只改这一层。

### 3.2 进程与会话模型

- **桥启动** → 写 `service.json`（兼容 `opencode serve --service` 格式：`{url, password}`，监听 `127.0.0.1:<随机端口>`，随机 token 密码）→ 桌面按 §1.2 顺序**自动发现**，无需任何配置。
- **每 OpenCode 会话 ↔ 一个 `pi --mode rpc` 子进程**（cwd = 该会话项目目录）。理由：桌面允许并行多会话各自跑任务，pi RPC 单进程只有一个当前 session；独立子进程天然隔离 abort/compact 状态。
  - 替代：单 pi 进程 + `switch_session`（省内存但串行化风险大，不推荐）。
- 子进程生命周期：空闲 N 分钟回收（transcript 已持久化在 pi 会话文件，重开无损）、崩溃退避重启、退出时清理。
- OpenCode `sessionID` ↔ pi 会话文件路径/id：桥内维护映射表并持久化（sqlite/json），保证桌面重启后会话列表稳定。

### 3.3 端点实现矩阵

| OpenCode 端点 | 桥的实现 | pi 侧 |
|---|---|---|
| `GET /api/info` | 静态构造：`version="pi-bridge/0.1 (+pi/<ver>)"`，`paths.tmp` 给桥临时目录，`capabilities.persistentPty` 按实现进度声明 | — |
| `GET /api/project` `/api/location` `/api/location/reload` | 桥自管项目注册表（目录 ↔ projectID）；reload 重扫 | cwd 即项目根 |
| `GET /api/session?…` | 扫描 `~/.pi/agent/sessions/`（按 cwd 过滤）+ 桥映射表 | 会话 JSONL 树 |
| `POST /api/session` | spawn 新 pi RPC 子进程（`--no-session` 或新会话文件） | `new_session` |
| `GET /api/session/{id}/message` | 全量：`get_entries`/`get_messages` → 翻译为 transcript parts；增量：桥内存缓冲 | `get_messages` `get_entries` |
| `POST …/prompt` | 透传 text/attachments（落临时文件转 image blocks）/model/agent | `prompt`（`set_model` 先行） |
| `POST …/interrupt` | — | `abort` |
| `POST …/compact` | — | `compact`（事件映射见 3.4） |
| `POST …/model` | providerID/modelID 桥映射表 | `set_model` / `get_available_models` |
| `POST …/agent` | 桥内置虚拟 agent 目录（如 build/plan 桥侧系统提示差异），或映射 pi skills | 无原生 agent 概念 |
| `POST …/command` `GET /api/command` | slash 命令目录 = pi `get_commands`（skills + prompt templates） | `get_commands` |
| `POST …/fork` | 语义对齐：OpenCode fork = 同会话分叉；实现为 pi `fork`/`clone` 后把新会话 id 映射回"同一桌面会话的分支"，M2 先按新会话降级 | `fork` `clone` |
| `POST …/revert*` | pi 会话是树 → revert = 切换 active leaf 到父节点，重发 last text | `get_tree` + 分支切换 |
| `…/permission…` | 见 3.5 | 扩展 `tool_call` |
| `…/form…` | 桥扩展经 rpc-extension-ui 弹问题 → form JSON | 扩展 UI |
| `GET /api/event` (SSE) | 事件翻译层（3.4） | 事件流 |
| `/api/fs/*` | 桥直接本地实现（read/list/find，**路径钉死在项目根**防逃逸） | — |
| `/api/config` | 构造：providers/models 来自 `get_available_models`；默认配置 | `get_available_models` |
| `/api/mcp` | 透传 pi MCP 配置与启停状态 | MCP |
| `/api/pty*` | portable-pty 桥自建终端会话（与 pi 无关的独立终端面板）；`bash_execution_update` 可选映射 | `bash` |
| `automation/job/plugin/integration/media` | **M1/M2 返回 404**（客户端自动降级 Unsupported）；M4 可映射 pi scheduler | 可选 |

### 3.4 SSE 事件翻译表（桥的核心价值）

| pi 事件 | → OpenCode SSE 事件 |
|---|---|
| `agent_start` | `session.busy` |
| `agent_settled{aborted}` | `session.idle` + `session.execution.{succeeded|interrupted}` |
| `agent_end{willRetry:true}` | `session.retry.scheduled` |
| `turn_start` / `turn_end` | `session.step.started` / `session.step.ended` |
| `message_update{assistantMessageEvent:text_delta}` | `session.text.{started→delta→ended}`（首 delta 前 合成 `step.first-token`） |
| thinking deltas（`message_update` contentIndex 指向 ThinkingContent） | `session.reasoning.{started,delta,ended}` |
| `message_start/end(role=user)` | `session.user.message` |
| `tool_execution_start` | `session.tool.called` + `session.tool.input.started` |
| `tool_execution_update` | `session.tool.progress` |
| `tool_execution_end(isError?)` | `session.tool.success` / `session.tool.failed` |
| `compaction_start/end(/failed)` | `session.compaction.{started,ended,failed}` |
| `message_end(role=assistant)` | `session.step.streamed` + `session.model.selected`（带 providerID/modelID） |
| `bash_execution_update` | （M3）映射 pty/工具进度 |
| 扩展 permission 请求 | `permissions`（SSE）→ 桌面审批 UI |

注意点（读 `model/transcript.rs` 得出的坑）：
- OpenCode 按 `(kind, ordinal)` 槽位放置 parts，delta 乱序/缺帧时它靠 gap 检测兜底 —— 桥必须**按 contentIndex 严格保序**转发 delta；
- OpenCode 在 part 结束时才落最终文本 —— 桥缓存每个 part 的最终值，`message_end` 时补发确定性快照，避免 UI 闪烁。

### 3.5 权限审批流（关键难点，双方语义天然对齐）

1. 桥随每个 pi 子进程注入自家扩展（`pi --mode rpc --extension ./pi-bridge-extension`）；
2. 扩展监听 `tool_call`（可 block），把 `{session, callID, tool, args…}` 通过 rpc-extension-ui/自定义记录发给桥；
3. 桥发 SSE `permissions` 事件 → 桌面弹审批；
4. 用户点击 → `POST /api/session/{id}/permission/{request}/reply` → 桥回写扩展 → `{block:true, reason:"user denied"}` 或放行；
5. 超时策略与 pi `--thinking`/安全设置对齐（如只读工具自动放行，与 pi 现有项目信任机制整合）。

### 3.6 分期实施

| 里程碑 | 范围 | 验收 |
|---|---|---|
| **M1 可聊天**（~1-2 周） | 桥骨架 + service.json 自动发现 + `/api/info` + `/api/project` + session CRUD + prompt/interrupt + SSE 8 个核心事件 + model 切换 | 桌面连接桥，单会话流式聊天、中断、换模型 |
| **M2 可日常用** | fs 三件套、command 目录、compact、fork、**权限审批闭环**、多会话并行、`/api/config` | 日常编码工作流全程在桌面 UI 完成 |
| **M3 完整功能** | ✅ pty/persistent-pty、✅ form、✅ media、✅ revert/树操作、✅ 权限审批、✅ inbox 排队（桥侧 FIFO + SSE 全面）、✅ subagents 虚拟子会话（方案 A）、✅ 交互 shell（!命令）、✅ 提示附件（图片双向） | 功能面与原 opencode server 对齐（automation 已在 M4 落地） |

**M3 暂缓项说明**：
- **inbox**：opencode 的后台任务/排队通知概念，pi 无直接对应（pi 的 steering/follow-up 是会话内消息队列），映射价值低且语义不清 → 桥 404 优雅降级（桌面对应 UI 隐藏）。
- **subagents**：pi 的子代理由 pi-subagents 以**进程内工具调用**实现，其活动已作为工具执行进度翻译到桌面；桌面的子代理行基于 opencode 的**子会话**模型（session.created + parentID），合成子会话事件保真度差、价值边际 → 暂缓，工具调用视图已可用。
| **M4 打磨/分发** | ✅ 打包安装器（Arch）+ ✅ CI/四平台 release/上游雷达；✅ automation 映射（`pi-bridge/docs/automation-mapping.md`，已实施）、✅ 双后端并存启动器（`pi-bridge/docs/dual-backend-plan.md`，默认启用）；~~web 版部署形态~~ 与 ~~桌面内嵌模式~~ 已决策放弃（2026-12-02：前者偏离本地主场景，后者违背零侵入原则） | 发布二进制 + CI |

---

## 四、上游实时同步方案

要同步的**两层上游**：
1. `anomalyco/opencode-rune`（本仓库 origin，主目标 —— 桌面本体）
2. `anomalyco/opencode`（官方 Electron 版 —— rune 已用 ledger 跟踪其变更；桥不受它影响，因为它只改桌面端）

### 4.1 仓库拓扑（保证同步零冲突的前提）

```
open-pi/
├── opencode-rune/          # 纯净跟踪 origin/dev。原则：树内零改动
│   └── (可选) patches/     # 若必须树内改动，仅限白名单小补丁（见 4.3）
├── pi-bridge/              # ★ 全部 pi 适配代码都在这里（独立 crate/repo）
│   ├── crates/pi-bridge/   #   桥服务器（axum）
│   ├── crates/pi-bridge-pi-rpc/  # pi RPC 协议层（隔离 pi 版本演进）
│   ├── extension/          #   注入给 pi 的扩展（tool_call 拦截/form UI）
│   ├── contract-tests/     #   OpenCode API 契约测试（见 4.4）
│   └── COMPAT.md           #   桥 ↔ opencode-rune rev 兼容矩阵
└── dist/                   # 打包产物：桌面 app + 桥二进制 + 启动器
```

规则：**任何 pi 适配需求先问"能否放桥里"，桥放不下才进树，进树必须走补丁系列流程（4.3）。**

### 4.1.5 一键同步脚本（本地首选）

`pi-bridge/scripts/sync-upstream.sh` 固化了同步流程：fetch → stash 树内 PI-PATCH → fast-forward 合并 → 恢复补丁（冲突自动解）→ rune pin 策略（默认跟随上游；`--pin-good` 回退到验证过的无乱码 rev，用于 rune#3085 类乱码回归）→ 输出重建/打包提示。契约自测 + 重建 + 打包是同步后的固定收尾。

### 4.2 自动同步流水线（GitHub Actions / 本地定时）

```
每 15 分钟 (cron):
 1. git fetch origin && dev 有新提交?
    ├─ 无树内补丁模式 → fast-forward 本地 dev，桥无感，重打包（可选）
    └─ 有补丁模式（pi 分支 = dev + N 补丁）
         2. git rebase origin/dev   （补丁系列自动重放）
              ├─ 无冲突 → 跑 scripts/arch-check.sh + scripts/guardrails.sh + cargo clippy/test
              │     ├─ 通过 → 自动 ff 主分支 + 通知
              │     └─ 失败 → 自动开 PR + 附失败日志
              └─ 冲突 → 自动开 PR（标 conflict），人工只处理冲突补丁
 3. 官方 ledger radar（每 6h）: bun scripts/upstream-sync-check.ts --append-draft
    → 自动 PR 更新 docs/upstream-sync/ledger.json 草稿行（人工复核照旧）
 4. 契约测试: 若上游 dev 改了 opencode-kit/src/client/** 或 servers/**（API 面）
    → 强制跑 pi-bridge/contract-tests（见 4.4），失败即阻断自动合并
```

关键设计：
- **补丁纪律**：树内补丁必须满足 ① 单一职责 ② 不碰 `opencode-kit` 客户端协议层（那是契约所在，改了必破坏桥）③ 每个 patch 有 `PI-PATCH:` 前缀 commit message 便于 rebase 冲突定位。经验上这类"接入型"改动可以压到 0～3 个补丁（默认发现路径指向桥、关于页文案、可选的品牌资源）。
- **实时性来源**：零侵入 → 99% 的上游提交可以纯 fast-forward，分钟级同步；人只介入冲突与契约破坏（预期每月个位数次）。

### 4.3 最小树内补丁白名单

**已落地补丁（PI-PATCH，未提交，待上游修复后可移除）：**

| 补丁 | 位置 | 原因 |
|---|---|---|
| `project_sessions.invalidate()` + session.deleted 调用 | `features/workspace-tools/src/home_project_sessions.rs`、`apps/desktop/src/session/events/incoming.rs`（共 16 行） | **上游 Rune 移植缺陷**：官方 SolidJS 版删除会话时失效 `projectSessionsQuery`，Rune 版漏了——选中项目的会话缓存不被任何服务器事件失效，删除的行被缓存合并回首页列表。桥端已穷尽所有事件（deleted/created/archived/moved 均不触达该缓存；健康周期 503 方案与 SSE 事件投递竞态被否），唯一修复点在桌面侧。已提交上游 issue #1856 |
| 文件面板 query 透传（Luau 面板） | `features/files/src/code_paths.rs`、`apps/desktop/src/surfaces/files/mod.rs`、`plugins/file/panel.luau` | 文件 picker 的搜索 query 需要带进 Luau 文件面板（其过滤器是面板自己的编辑器 `ctx:CreateEditor`，非原生 `FilesPane.filter`）——`file:open:<query>` 以实例 key 带 query，面板自种子编辑器；原生 picker 的上游增强被有意放弃（保留 PI-PATCH 侧） |
| `REUSE_SERVER` 允许 release 模式 | `apps/desktop/src/workspace/servers/sidecar/mod.rs`（1 行） | 原逻辑 `reuse = !packaged && flag(...)` 使 release 构建忽略 `OPENCODE_DESKTOP_REUSE_SERVER`——打包分发的桌面无法收编自定义服务器（pi-bridge）而总是自 spawn。改为 `reuse = flag(...)`（opt-in 环境变量，release 同样生效），release 包的一键启动依赖此补丁 |
| 文件选择器预填充（3 文件） | `features/files/src/code_paths.rs`、`apps/desktop/src/surfaces/files/mod.rs`、`plugins/file/panel.luau` | **上游 Rune 移植缺陷**：官方 `openPicker` 预填共享过滤器，Rune 版把过滤器拆成 Rust `FilesPane.filter` 与 Luau 插件自建 editor 两套状态——点击多重匹配的文件引用时，预填写进无人渲染的那个，用户看到空过滤器的文件树。补丁让 query 随 launcher 实例传递（`file:open:<query>`），Luau 面板按实例一次性 SetText。已提交上游 issue #2135 |
| ~~rune pin 回退至 `8705dbea`~~ **已移除（2026-12-01）** | — | **rune 文本栈 CJK glyph 缺陷**（同文档常用汉字部分渲染为 tofu）曾需 pin 回退。bisect：`8705dbea`（好）↔ `13a562d9`（text refactor，坏）。已报 rune issue #3085；上游在 `13c24067` 前修复（实测同一会话中文全部正常）。现跟上游最新 pin，树回归**零侵入**。注意：上游新代码可能依赖更新的 rune feature（如 `x11`），pin 回退有编译不兼容风险——回归时优先找上游最新 rev 是否已修，回退是最后手段 |

以下为原计划预计（未需要）：

### 4.3.1 原预计白名单

| 补丁 | 目的 | 可避免吗？ |
|---|---|---|
| 默认服务发现指向 `pi-bridge` 的 service.json 路径 | 开箱即连 pi | 可避免（让桥直接写 `~/.config/opencode/service.json`，**推荐：0 补丁**） |
| 关于页/品牌文案 | 标识 pi 版 | 可避免 |
| features/settings 加"pi 会话目录"设置项 | 直接改 `~/.pi/agent/sessions` | 可避免（桥读环境变量即可） |

→ 结论：**目标形态是 0 树内补丁**，opencode-rune 目录保持与 origin/dev 完全一致（`git diff origin/dev` 恒为空），同步退化为 fast-forward。

### 4.4 契约测试（"完美适配"能持续成立的机制）

- 在 `pi-bridge/contract-tests/` 维护一套**黑盒 API 契约测试**：起桥 + 用与 opencode-kit 相同的请求序列断言响应形状（端点 §1.3 全集 + SSE 事件序列）；
- 契约来源双保险：① 从上游 `anomalyco/opencode` 官方 server 的 OpenAPI/spec 抽取；② 从本仓库 `opencode-kit` 源码的路径/字段引用生成（本文档 §1.3 即首次产出）；
- CI 门禁：上游同步 PR 触碰 `opencode-kit/src/client/**`、`crates/opencode-servers/**`、`model/*.rs` 时必须跑契约测试 → 桥绿灯才允许自动合并。
- 这把"上游改了 API 桥不知道"的风险从**运行时惊喜**变成**同步时红绿灯**。

---

## 五、风险与对策

| 风险 | 等级 | 对策 |
|---|---|---|
| 上游 SSE 事件/字段语义漂移 | 高 | 契约测试门禁（4.4）+ 桥事件层单测快照 |
| pi RPC/事件格式演进 | 中 | pi 协议层独立 crate + pi 版本锁定 + 升级 changelog 看护 |
| 权限流 UX 细节（form/inbox/异步审批超时） | 中 | M2 专测；先只读工具自动放行策略 |
| 多会话并发 × 每 session 一子进程的内存 | 低 | 空闲回收 + 会话文件持久化恢复 |
| fork/revert 树语义差异（线性 transcript vs pi 树） | 中 | M3 用 `get_tree` 做分支切换映射；M2 先降级为新会话 |
| Windows/macOS PTY 与路径差异 | 中 | portable-pty + 路径统一桥内规范化 |
| 桥挂了桌面显示离线 | 低 | health 状态机已按"服务不可用"处理，systemd/launchd 保活桥 |

---

## 六、第一步落地清单

1. **骨架验证（第 1-2 天）**：`pi-bridge` 起一个只实现 `GET /api/info` + `GET /api/event`（空 SSE 心跳）+ 写 `service.json` 的最小服务 → 启动桌面确认"已连接"（验证 §1.2 的发现与健康检查行为）。
2. **M1 聊天闭环（第 1 周）**：session CRUD + prompt + 8 个核心 SSE 事件 → 桌面里和 pi 流式对话。
3. **权限闭环（第 2 周）**：桥扩展 + permission 事件 + reply 端点 → 桌面审批 pi 的写文件/命令。
4. **同步流水线（并行做）**：加 `upstream` remote + Actions cron + 契约测试骨架，确认 `git diff origin/dev` 恒为空。
5. 按里程碑表推进 M2/M3/M4。

---

## 附：分析依据（关键源码定位）

- 客户端协议与发现：`crates/opencode-kit/src/client.rs`、`client/worker.rs`、`client/hub.rs`、`local_service.rs`、`servers/probe.rs`、`servers/link.rs`、`pairing.rs`
- 健康检查无版本门槛：`crates/opencode-servers/src/health.rs:366`
- 端点优雅降级：`crates/opencode-kit/src/client/{automations,jobs,plugins}.rs`
- transcript/part 槽位模型：`crates/opencode-kit/src/model/transcript.rs`
- 上游台账：`docs/upstream-sync/ledger.{md,json}`、`scripts/upstream-sync-check.ts`
- pi 侧：`pi/docs/{rpc,rpc-commands,json,message-types,session-format,extensions,rpc-extension-ui,sessions}.md`
