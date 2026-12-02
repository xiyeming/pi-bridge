# Automation 映射调研（M4）

> **状态：已实现（2026-12-02）**。`automation.rs`（调度器 + 存储 + nextDueAt）+
> `api/automations.rs`（六端点 + /internal/automation）+ `extension/pi-bridge-automation.js`
> （automation 工具）+ `/automation` 命令模板注入。E2E 验证：调度触发/暂停/删除、
> 模型经命令模板调工具创建的全链路。附带修复：打包环境扩展解析（`<prefix>/share/pi-bridge/
> extensions/`，此前生产环境审批扩展静默缺失）。
>
> 结论：官方 creation 走「agent 工具 + /automation 命令」，管理走 REST（桌面只读列表 +
> pause/resume/delete，纯轮询无 SSE 事件）。桥自建调度器（pi 无原生调度能力），
> 创建通道复用 approval 扩展同款回调模式。

## 一、官方架构（anomalyco/opencode@dev 源码实证）

| 组件 | 位置 | 说明 |
|---|---|---|
| 调度器 + 存储 | `packages/core/src/automation.ts` + `automation/sql.ts` | sql 持久化，按 nextDueAt 触发 |
| Agent 工具 | `packages/core/src/tool/plugin/automation.ts` | `automation.{create,list,pause,resume,delete}` 五个工具，内部插件注册 |
| `/automation` 命令 | `packages/core/src/plugin/command/automation.txt` | 纯提示词模板：教模型用 automation 工具管理，一行回复结果 |
| REST | `packages/server/src/handlers/automation.ts` | 见下方端点清单 |
| 桌面 UI | rune `apps/desktop/src/surfaces/automations/` | **只读管理面**：轮询列表 + pause/resume/delete + 详情；创建在会话里通过 /automation 完成 |

### 数据模型（`packages/schema/src/automation.ts` ↔ rune `model/automation.rs`）

```
Trigger: At {at, tz?} | Every {every, tz?} | Cron {cron, tz?} | Event {server, event, args?}
Action:  Prompt {prompt, to: Session(id)|Subagent(agent)} | Code {code, args?} | Shell {command}
Status:  active | paused | done
Outcome: fired | late | skipped | disabled | failed | expired
字段:    id, name, projectID, sessionID?, directory, trigger, tz, action,
         expires?, status, nextDueAt?, runCount, lastRunAt?, lastOutcome?, lastOutput?, time
```

### REST 端点（`plugin/skill/opencode/api/automation.md`）

```
GET    /api/experimental/automation[?sessionID=|directory=]   列表（桌面轮询）
POST   /api/experimental/automation                           直接创建（REST 通道）
GET    /api/experimental/automation/{id}                      详情
DELETE /api/experimental/automation/{id}                      删除（204）
POST   /api/experimental/automation/{id}/pause | /resume      暂停/恢复
```

桌面能力探测：`GET /api/command` 里有无 `automation` 命令（`has_slash_command`）——
决定 UI 是否提示"在会话中用 /automation 创建"。**桥当前 404 → UI 整体隐藏（优雅降级中）。**

## 二、pi-bridge 映射设计

### 2.1 逐项映射

| 官方 | 桥实现 | 判定 |
|---|---|---|
| 调度器（sql） | tokio 定时任务（30s tick）+ `<state_dir>/automations.json` | ✅ 自建 |
| Trigger At / Every / Cron | `nextDueAt` 计算：一次性 / 固定间隔 / cron 表达式（`cron` crate），tz 用 `chrono-tz` | ✅ |
| Trigger Event（MCP 事件） | pi 的 MCP 无事件推送面 | ❌ 创建时拒绝（422 + 说明） |
| Action Prompt → Session | `ensure_live` + prompt；**busy 时走 inbox queue**（刚落地的能力，天然契合） | ✅ |
| Action Prompt → Subagent | 新建会话执行 prompt（pi 无 agent 概念，退化为独立会话） | ✅ 降级 |
| Action Shell | 独立进程执行（复用 `shells.rs` 的思路，无需会话） | ✅ |
| Action Code（Code Mode JS） | pi 无 Code Mode | ❌ 创建时拒绝 |
| REST 六端点 | 直接实现 | ✅ |
| `/automation` 命令 + 五个工具 | 见 2.2 | ✅ 扩展注入 |
| SSE 事件 | **不需要**——桌面纯轮询（`surfaces/automations/source.rs` 的 polling 状态机） | ✅ 省掉 |

### 2.2 创建通道（关键设计）

官方靠 pi 侧不存在的 `automation.*` 工具。桥复用 **approval 扩展同款模式**：

```
extension/pi-bridge-automation.js（新注入扩展）
  └─ 注册 automation 工具（create/list/pause/resume/delete）
       └─ execute → POST /internal/automation（Bearer token，同 /internal/permission）
            └─ 桥写入 automations.json + 重算 nextDueAt

/api/command 列表注入 "automation" 命令（官方 automation.txt 模板复刻，
  把 "tools.automation.create" 措辞改为 pi 工具名）
POST /session/{id}/command name=automation → 走现有 prompt 注入链路，
  模型调 automation 工具 → 扩展回调桥 → 创建成功
```

桌面 `has_slash_command` 探测到 `automation` → UI 显示创建引导，闭环完成。

### 2.3 触发执行语义

- 30s tick：捞 `status==active && nextDueAt<=now` → 逐个 fire → 记 outcome/runCount/lastRunAt/lastOutput（截断）→ 重算 nextDueAt（At 一次性 → done）
- 迟到判定：超过宽限（如 5min）记 `late`；会话正忙 → prompt 入 inbox 队列（记 `fired`）
- `expires` 过期 → `expired` + status=done
- 桥停机期间错过的触发：重启后按 `late` 补一次（At）或重算下一次（Every/Cron）——与官方 `late`/`skipped` 语义对齐

### 2.4 工作量拆解

| 模块 | 行数估计 |
|---|---|
| `automation.rs`（类型 + 存储 + nextDueAt + tick 调度 + fire 执行） | ~400 |
| `api/automations.rs`（六端点） | ~150 |
| `extension/pi-bridge-automation.js`（五工具 + 回调） | ~120 |
| 命令注入 + run_command 拦截 | ~50 |
| 单测（cron 计算、fire 语义、暂停/恢复）+ 契约检查 | ~100 |
| 依赖：`cron` + `chrono-tz` | — |

## 三、风险

| 风险 | 等级 | 对策 |
|---|---|---|
| 模型不按模板调工具（创建体验不稳定） | 中 | 命令模板复刻官方措辞；工具描述写清 trigger/action schema |
| cron/tz 边界（夏令时等） | 低 | 用成熟 crate，不自实现 |
| 桥停机错过触发 | 低 | late/skipped 语义兜底，automations.json 持久化 |
| Prompt→Subagent 语义降级 | 低 | 文档注明：桥实现为新会话而非子代理 |

## 四、已放弃的 M4 项（2026-12-02 决策）

- **web 版部署形态**：桥绑定 127.0.0.1 + Basic 认证，远程部署需要 `--bind`、TLS、认证强化、
  WASM 前端的 CORS/配对链路验证——投入大且与"本地桌面 + 本地 pi"的主场景偏离，放弃。
- **桌面内嵌模式**（apps/desktop 直接链接桥库）：违背项目"树内零侵入、上游纯
  fast-forward"的核心原则，放弃。
