<p align="center">
  <img src="docs/assets/logo.svg" alt="pi-bridge" width="72" height="72">
</p>

<h3 align="center">pi-bridge</h3>

<p align="center">
  OpenCode Server API 兼容桥 —— 让 <a href="https://github.com/anomalyco/opencode-rune">opencode-rune</a> 桌面端以 <a href="https://github.com/badlogic/pi-mono">pi</a> 为 agent 引擎。<br>
  桌面零改动，pi 全能力：会话、模型、工具、扩展、MCP，全部原生可用。
</p>

<p align="center">
  <a href="README.md"><img src="https://img.shields.io/badge/lang-中文-e9e9e9?style=flat-square&labelColor=161616" alt="中文" height="20"></a>
  <a href="README.en.md"><img src="https://img.shields.io/badge/lang-English-242424?style=flat-square&labelColor=161616" alt="English" height="20"></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/rust-1.99%2B-242424?style=flat-square&labelColor=161616" alt="Rust 1.99+" height="20">
  <img src="https://img.shields.io/badge/license-MIT-242424?style=flat-square&labelColor=161616" alt="License: MIT" height="20">
  <img src="https://img.shields.io/badge/engine-pi-242424?style=flat-square&labelColor=161616" alt="Engine: pi" height="20">
  <img src="https://img.shields.io/badge/desktop-opencode--rune-242424?style=flat-square&labelColor=161616" alt="Desktop: opencode-rune" height="20">
  <img src="https://img.shields.io/badge/contract%20tests-23%20passing-242424?style=flat-square&labelColor=161616" alt="Contract tests: 23 passing" height="20">
</p>

<p align="center">
  <code>opencode-rune 桌面 ──(OpenCode Server API)──▶ pi-bridge ──(JSONL stdio)──▶ pi --mode rpc</code>
</p>

## 为什么

[opencode-rune](https://github.com/anomalyco/opencode-rune) 是 OpenCode Desktop 的 Rust 重写（Metal / DX12 / Vulkan / WebGPU 三端原生 + 浏览器版），但它只连 OpenCode Server。[pi](https://github.com/badlogic/pi-mono) 是另一个强大的编码 agent（扩展系统、技能、MCP、会话树），但没有桌面 GUI。pi-bridge 在两者之间做协议翻译：

- **桌面端保持上游原样**（`git diff origin/dev` 恒为空）—— 上游更新纯 fast-forward，零冲突
- **pi 适配全部在桥里** —— pi 升级只改桥的 `pi_rpc` 协议层
- **契约自测做门禁** —— 上游改了 API 面，桥的红绿灯立刻知道

## 功能

| 功能 | 说明 |
| --- | --- |
| **聊天闭环** | 流式对话（reasoning / text 增量）、工具调用、模型 / agent 切换、中断、错误传播 |
| **会话持久化** | 桥重启不丢会话：注册表 + pi 会话文件冷恢复，`switch_session` 接续上下文 |
| **权限审批** | pi 的写文件 / 命令等工具调用 → 桌面审批卡片（once / always / reject），超时 fail-safe 拒绝 |
| **交互表单** | pi 扩展的 `ctx.ui.select / confirm / input / editor` → 桌面问题 dock |
| **终端面板** | persistent-pty：桌面终端标签 → 桥托管的真实 shell（WebSocket 流式） |
| **图片预览** | pi 工具结果里的图片（截图等）→ 桌面附件预览 |
| **命令列表** | pi 的扩展命令 / 提示模板 / 技能 → 桌面 `/` 命令面板，斜杠命令直接执行 |
| **思考级别** | 桌面模型选择器的 effort 菜单（off/minimal/low/medium/high）→ pi `set_thinking_level`，随会话持久、冷恢复重放；`/thinking` 命令可查看/循环 |
| **成本对账** | 回合/压缩结束用 pi `get_session_stats` 对账总成本（含工具上报、压缩及 pi 1.8 `pi.appendUsage()` 的子代理用量），`session.usage.updated` 实时推送 |
| **MCP 管理** | 桌面 MCP 设置/连接页 ↔ pi 的 `~/.pi/agent/mcp.json` 与 `<项目>/.pi/mcp.json`（项目覆盖规则同 pi）；开关后回收空闲子进程使配置生效 |
| **原生 fork** | `POST /fork` 走 pi RPC `fork`（子进程原生分支并切换），承接新文件为新桌面会话；RPC 不可用时自动回退 JSONL 复制 |
| **pi 级控制命令** | `/export`（export_html 导出 HTML）、`/auto-compact`、`/auto-retry`、`/steering`、`/follow-up`、`/clear-queue`（桥内 inbox + pi 队列），反馈以合成消息出现在时间线 |
| **改名同步** | 桌面重命名会话 → pi `set_session_name`（活子进程即发，冷会话在下次唤醒时补写） |
| **compact / fork / revert** | 上下文压缩、会话分叉（含边界截断）、回滚（两段式 stage / commit） |
| **模型目录** | pi 配置的供应商 / 模型（`get_available_models`）→ 桌面模型选择器 |
| **多项目** | 主页添加项目即解析注册（resolve-or-create），会话/终端/fs 按项目隔离，pi 子进程在项目目录运行 |
| **VCS 审查面板** | `/api/vcs` 状态 / diff / 分支（项目目录内运行 `git`）——桌面审查面板显示真实变更 |
| **成本跟踪** | 会话成本从 pi 步进用量累计，`session.usage.updated` 实时推送，冷恢复重建累计值 |
| **文件浏览** | `/api/fs/{list,find,read}`，按项目根 confinement 防越界 |
| **删除同步** | 删除会话实时从桌面列表移除（含上游 Rune 缓存缺陷的补丁） |
| **子代理会话** | pi-subagents 的子代理（single / workflow）合成为桌面子会话：运行胶囊、父时间线 task 行跳转、可打开的子 transcript（终态持久化，重启可回看） |
| **排队消息（inbox）** | busy 时 `delivery:"queue"` 的 prompt 进入可见队列：桌面队列 UI、取消 / 转 steer、turn 自然结束后逐条投递，重启不丢 |
| **交互 shell（!命令）** | `!cmd` 跑 pi 原生 bash（输出进上下文），运行胶囊 + 输出分页读取 + transcript shell 消息 + 完成通知 |
| **定时任务（automation）** | `/automation` 会话内创建（注入扩展提供 automation 工具），at/every/cron 调度，prompt（busy 自动入队）/子代理/shell 动作，桌面列表暂停/恢复/删除 |

## 快速开始

### 安装

```sh
# 构建
cargo build --release

# 或用 Arch 打包脚本（产出 opencode-pi-*.pkg.tar.zst）
pkg/build.sh
sudo pacman -U pkg/*.pkg.tar.zst
```

### 启动（推荐：一键启动器）

安装后使用 `opencode-pi` 启动器——**自动同时启动桥和桌面**，且**生命周期绑定**（关闭桌面窗口，桥跟随退出，不留孤儿进程）：

```sh
opencode-pi ~/your-repo    # 桥在项目目录运行；不带参数则用 $HOME
```

启动器流程：

1. 竞争清理：终止可能抢注 `service.json` 的官方 `opencode serve`
2. 检测桥是否在运行（在 → 复用；不在 → 启动并等待 `PI-BRIDGE-READY`）
3. 注册校验：`service.json` 必须指向本桥（被抢占 → 自动重启桥重新注册）
4. 启动 opencode-rune 桌面（`OPENCODE_DESKTOP_REUSE_SERVER=1` 收编桥）
5. 桌面退出 → 桥跟随退出

会话数据在持久目录（`~/.local/state/pi-bridge/sessions/`），关闭桌面**不丢数据**，下次启动完整恢复。桥日志在 `~/.local/state/opencode/pi-bridge.log`。

### 双后端切换（pi ↔ 官方 opencode）

桌面原生支持多服务器：启动器**默认并存启动**官方 `opencode serve`，两个后端同时在线、会话级自由切换：

```sh
opencode-pi                   # 双后端并存（默认）
opencode-pi --no-opencode     # 仅 pi 后端
```

启动器会以**固定端口 + 固定密码**拉起官方服务（默认 `127.0.0.1:4096`，凭据存于
`~/.local/state/opencode/opencode-backend.env`，跨重启不变），且**不写 service.json**
（不参与收编，与桥互不干扰）。首次使用在桌面添加一次：

> Settings › Servers › Add server → 地址 `http://127.0.0.1:4096` + env 文件里的密码

之后两个服务器并列：Home 聚合两边会话，新建会话时选后端，不同后端的会话可并排打开。
注意：会话不跨后端迁移（存储各自独立）；官方后端的模型配置走它自己的
`opencode.json`/auth。详见 [`docs/dual-backend-plan.md`](docs/dual-backend-plan.md)。

### 单独启动桥

```sh
# 桥会注册到 OpenCode 的 service.json，桌面自动发现
pi-bridge --project ~/your-repo

# 开发场景：桥 + 桌面一起干净重启
scripts/dev-restart.sh
```

桥 stdout 输出一行 `PI-BRIDGE-READY {"url":…,"password":…}`，诊断走 stderr。

### 开机自启（可选）

Hyprland（`~/.config/hypr/hyprland.conf`）：

```sh
exec-once = opencode-pi ~/your-repo
```

或 systemd 用户服务（桥崩溃自动重启）：

```sh
systemctl --user enable --now pi-bridge  # 单元文件需按环境生成
```

### 命令行选项

| 选项 | 说明 |
| --- | --- |
| `--port <N>` | 监听端口（默认 OS 分配，始终绑 127.0.0.1） |
| `--project <DIR>` | 暴露的项目目录（默认当前目录） |
| `--password <S>` | 固定认证密码（默认每次随机） |
| `--pi-bin <PATH>` | pi 二进制（默认 `$PI_BRIDGE_PI_BIN`，否则 PATH 上的 `pi`） |
| `--session-dir <DIR>` | pi 会话文件存储目录 |
| `--default-model <P/M>` | 钉在模型选择器首位的模型（默认跟随 pi 配置） |
| `--approval-extension <PATH>` | 权限审批扩展（默认 `extension/pi-bridge-approval.js`） |
| `--safe-tools <LIST>` | 免审批工具（默认 `read,grep,glob,ls,find,todo`） |
| `--no-approval` | 关闭权限审批流 |
| `--no-register` | 不写 `service.json`（配合桌面 Connect 手动添加） |

## 架构

```
┌─ opencode-rune 桌面 ─────────┐      ┌─ pi-bridge ───────────────────┐      ┌─ pi 子进程 ──┐
│  opencode-kit 客户端          │      │  axum HTTP + SSE + WebSocket   │      │  --mode rpc   │
│  (REST + SSE /api/event)     │─────▶│  ├─ 协议翻译（事件/消息/目录）  │─────▶│  JSONL stdio  │
│                              │◀─────│  ├─ 会话注册表 + 持久化         │◀─────│  每会话一个   │
│  审批卡片 / 问题 dock /       │      │  ├─ 权限审批（挂起-回复）       │      │  扩展注入:    │
│  终端 / 图片预览              │      │  ├─ pty 管理（portable-pty）    │      │  tool_call    │
└──────────────────────────────┘      │  └─ pi_rpc 协议层（隔离 pi 演进）│      │  拦截 → 审批  │
                                      └────────────────────────────────┘      └───────────────┘
```

- **每会话一个 pi 子进程**：隔离 abort / compact 状态，崩溃不拖垮其他会话；空闲回收，transcript 持久化在 pi 会话文件，重开无损。
- **权限审批**：桥给每个 pi 子进程注入 [`extension/pi-bridge-approval.js`](extension/pi-bridge-approval.js)，拦截 `tool_call` → 桥挂起 HTTP 请求 → SSE `permission.asked` → 桌面审批 → 回复放行 / 拒绝。安全工具（read / grep 等）免审批；通道失败 / 超时（10 分钟）默认拒绝。

## 跨平台

桥本体（Rust）三平台可编译运行：

| 平台 | 构建 | 启动器 | 说明 |
| --- | --- | --- | --- |
| **Linux** | `cargo build --release` | `pkg/opencode-pi.sh` | Arch 包：`pkg/build.sh` + `pacman -U` |
| **Windows** | `cargo build --release --target x86_64-pc-windows-gnu` | `pkg/opencode-pi.ps1`（PowerShell） | 默认 shell：PowerShell → cmd；ConPTY |
| **macOS** | `cargo build --release`（在 macOS 上） | `pkg/opencode-pi.sh` | 默认 shell：zsh → bash |

服务发现路径全平台统一（`~/.local/state/opencode/service.json`，XDG 风格），桌面在各平台都探测该位置。Windows 交叉检查：`cargo check --target x86_64-pc-windows-gnu`。

## 关键契约

桥的行为逐条对照 opencode-kit 客户端源码，契约自测（[`scripts/contract-check.py`](scripts/contract-check.py)）覆盖：

| 契约 | 客户端出处 |
| --- | --- |
| `Authorization: Basic base64("opencode:<pw>")` | `opencode-kit/src/client.rs` |
| `/api/info`：`version` 必需，`paths.tmp`、`capabilities.persistentPty` 等 | `servers/probe.rs ServerInfo::from_json` |
| SSE：`data: {json}` 行、首条 `server.connected`、25s 读空闲上限（桥 10s 心跳） | `client.rs events()` / `client/streams.rs` |
| 未实现端点 404 / 405 / 501 = 优雅降级 | `client/{automations,jobs,plugins}.rs` |
| `service.json` 注册格式 + 收编探测（version / pid 一致） | `local_service.rs` / `sidecar/service.rs` |
| 消息页 `{"data":[...]}` 信封、模型键名 `id`（非 `modelID`） | `model/parse.rs` |
| 会话级模型 / 权限 / 表单 / inbox 的 SSE 事件形状 | `model/transcript.rs` / `pending.rs` |

## 上游同步（防乱码）

用一键同步脚本（自动处理树内 PI-PATCH 的 stash/恢复、rune pin 策略）：

```sh
pi-bridge/scripts/sync-upstream.sh            # 合并上游 + 跟随 rune pin（推荐）
pi-bridge/scripts/sync-upstream.sh --pin-good # 强制回退到验证过的无乱码 rev（乱码回归兜底）

# 同步后：重建 + 打包
cd ../opencode-rune && cargo build --profile release-thin -p opencode-desktop --no-default-features --features knobs
cd ../pkg && ./build.sh
```

**rune 乱码背景**：rune 引擎曾有 CJK glyph 渲染缺陷（同文档部分汉字渲染为豆腐块，rune#3085），bisect 锁定 `8705dbea`（好）↔ `13a562d9`（text 重构，坏）之间引入；上游已于 `13c24067` 修复。现跟随上游最新 pin（修复已进 rev 链）；若未来回归，`--pin-good` 回退到最后验证点 `8705dbea`（注意：新上游代码可能依赖更新的 rune feature，回退有编译不兼容风险）。

**树内 PI-PATCH**（[`docs/pi-adaptation-plan.md`](docs/pi-adaptation-plan.md) §4.3 白名单，上游同步时保留）：

| 补丁 | 说明 |
| --- | --- |
| `session.deleted` → `project_sessions.invalidate(&server)` | 上游已提供失效 API（issue #1856 被采纳），但**事件处理器里的调用**还没进上游；删除的会话行残留首页列表 |
| `REUSE_SERVER` 允许 release 模式 | 1 行，让打包分发的桌面能收编 pi-bridge |

## 开发

```sh
cargo build && cargo clippy          # 构建 + 检查（零警告标准）
scripts/contract-check.py --help     # 契约自测
scripts/dev-restart.sh               # 干净重启桥 + 桌面
```

详细设计与里程碑：[`docs/pi-adaptation-plan.md`](docs/pi-adaptation-plan.md)

## 状态

- ✅ M0 连接面 / M1 聊天闭环 + 持久化 / M2 权限 + compact + fork + revert + fs + 模型目录 + 删除同步 / M3 form + pty + media + 命令列表 + 多项目 + VCS 审查 + 成本跟踪 + 子代理虚拟会话 + inbox 排队 + 交互 shell / M4 CI + 四平台 release + automation
- ⏸ mcp 面板 / move / background：桥 404 优雅降级（桌面对应 UI 自动隐藏）；automation 的 event 触发与 code 动作无 pi 对应，创建时拒绝
- 契约自测 23 项全绿，`clippy` 零警告

## License

[MIT](LICENSE)
