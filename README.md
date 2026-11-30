# pi-bridge

OpenCode-Server-API 兼容桥，后端驱动 [pi](https://github.com/badlogic/pi-mono) 编码代理（`pi --mode rpc`）。
让 opencode-rune 桌面端**零改动**地以 pi 为 agent 引擎。

```
opencode-rune 桌面/Web ──(REST + SSE /api/event)──▶ pi-bridge ──(JSONL stdin/stdout)──▶ pi --mode rpc
```

## 状态

- **M0 — 连接面** ✅：自动发现、`/api/info`、SSE（握手+心跳）、Basic 认证、优雅降级。契约自测 25/25。
- **M1 — 聊天闭环** ✅：session CRUD（收编客户端 id）、prompt（含 id 幂等 + busy 自动 steer 排队）、`…/model` `/…/agent` 切换、interrupt、SSE 事件翻译全链路（reasoning/text/tool/step/execution）、错误传播（pi 429 等显示为桌面错误气泡）、**会话持久化**（registry.json + 冷恢复 + `switch_session` 接续上下文，重启不丢会话）。
- **M2（进行中）**：
  - ✅ `/api/model` `/api/provider` `/api/agent` `/api/config`（pi 目录子进程 `get_available_models`+`get_state`，默认模型纯 pi 侧决定，`--default-model` 可覆盖）
  - ✅ `/api/fs/{list,find,read}`（项目根 confinement：越界 403、不存在 404）
  - ✅ **权限审批闭环**：`extension/pi-bridge-approval.js` 注入 pi 子进程（`-e` + 回调 env），拦截 `tool_call` → 桥 `POST /internal/permission`（挂起等待）→ SSE `permission.asked` → 桌面审批 → `…/permission/{request}/reply`（once/always/reject）→ 放行/拒绝；`always` 记忆 (session,tool)；通道失败/超时(10min)默认拒绝（fail-safe）；安全工具（read/grep/glob/ls/find/todo）免审批，`--safe-tools` 可调，`--no-approval` 关闭
  - ✅ **compact**：`POST …/compact`（fire-and-forget，压缩是分钟级运行）+ pi `compaction_*` → `session.compaction.*` 翻译 + mirror compaction 消息
  - ✅ **fork**：`POST …/fork`（`{"before": msgID}` 可选）——pi 会话文件级复制 + 祖先链截断，分支冷启动接续对话
  - ✅ **revert**：`revert/stage` → `revert/commit` 两段式（真截断 pi 文件 + mirror，备份 .revert-bak）+ `DELETE /revert` 撤销 + `session.revert.committed {to}` 桌面同步截断；`interrupt` 获得回滚语义（冷会话撤回悬挂 prompt 解除永久"工作中"）
  - ✅ **form（交互问答）**：pi 扩展 UI 对话框（`ctx.ui.select/confirm/input/editor`）→ 桥 FormHub → `form.created` SSE → 桌面问题 dock → `POST …/form/{id}/reply` → `extension_ui_response` 回传 pi 解除阻塞；`DELETE` 取消、`timeout` 自动过期、`GET …/form` 重读；实测 confirm/select/input 三连环全流程
  - ✅ **persistent-pty（终端面板）**：`capabilities.persistentPty: true` 解锁桌面终端；桥用 portable-pty 托管 shell，REST（session 级 list/create、rename、remove、snapshot、connect-token）+ WebSocket（attached → 全量历史回放（head:0 免 checkpoint）→ replay_complete → 实时输出；输入帧 `[0x01][cols][rows][data]`、resize 帧、exited/4404）；实测 echo 命令往返
  - ✅ **media（图片预览）**：pi 工具结果的 `{type:"image"}` 块转换为桌面 `type:"file"` 附件（`state.content` + SSE `content`），桌面渲染为图片预览；实测 chrome-devtools 截图 + read 读图均出附件
  - ⬜ inbox、subagents（M3 剩余）

## 用法

```sh
pi-bridge                    # 绑定 127.0.0.1 随机端口，写 service.json，暴露当前目录
pi-bridge --port 4096 --project ~/myrepo --password mytoken
pi-bridge --no-register      # 不动 service.json（配合桌面 Connect 手动添加）
```

stdout 输出一行 `PI-BRIDGE-READY {"url":…,"password":…,"pid":…,"registered":…}` 供脚本抓取；诊断走 stderr。

生命周期行为：
- 注册写入 `<XDG_STATE_HOME>/opencode/service.json`（格式与 `opencode serve --service` 一致）；
- 已有注册 → 备份为 `service.json.pi-bridge-bak`，优雅停机时还原；
- 已有注册属于**活进程** → 拒绝接管并提示（`--no-register` 可跳过）。

## 契约自测

```sh
cargo build
./target/debug/pi-bridge --port 18473 --project . --state-dir /tmp/pb-state --tmp-dir /tmp/pb-tmp &
python3 scripts/contract-check.py --url http://127.0.0.1:18473 --password <PI-BRIDGE-READY 里的 password> \
    --expect-registered --state-file /tmp/pb-state/opencode/service.json
```

每条断言对应 opencode-kit 源码的一处具体行为（脚本头部有对照表），是上游同步时的**门禁**：opencode-kit 的客户端协议层有变动时，此脚本失败即桥需要适配。

## 关键契约（对照 opencode-rune 源码）

| 契约 | 客户端出处 | 桥的实现 |
|---|---|---|
| `Authorization: Basic base64("opencode:<pw>")` | `opencode-kit/src/client.rs:195` | `auth.rs` |
| `/api/info`：`version`(必需), `pid`, `hostname`, `urls`, `paths.tmp`, `capabilities.persistentPty` | `servers/probe.rs` `ServerInfo::from_json` | `api/mod.rs` `info` |
| SSE：200 + `text/event-stream`；`data: {json}` 行；首条 `server.connected`；`server.heartbeat` 被忽略；读空闲上限 25s | `client.rs:693 events()` / `client.rs:776 event_line()` / `client/streams.rs`(idle=25s) | `api/events.rs` + hub 心跳 10s |
| 未实现端点 404/405/501 = "不支持"，桌面优雅降级 | `client/{automations,jobs,plugins}.rs` | fallback |
| `service.json`（state 目录注册格式） | `local_service.rs` | `discovery.rs` |
| `/api/project` 元素 / `/api/location` 形状 | `project.rs parse_project/parse_location` | `project.rs` |
| 健康检查无硬版本门槛：`/api/info` 应答即可用 | `opencode-servers/src/health.rs:366` | version 如实上报 |
| **注册收编探测**：`service.json` 的 `version` 必须与 `/api/info` 返回的 `version` **逐字一致**，且 `pid` 必须与 `/api/info` 的 `pid` 相等，否则桌面不收编而是自己 spawn `opencode serve` | `apps/desktop/.../sidecar/service.rs probe_result` | `state.rs info_version()` 单一来源 |
| **dev 模式收编开关**：`OPENCODE_DESKTOP_REUSE_SERVER=1` 启动桌面 → 读取注册文件收编活服务而不 spawn（packaged 构建无此开关，需走 Connect 配对或一行补丁） | `apps/desktop/.../sidecar/mod.rs server_flags` | E2E 实测通过 |

## 真实 E2E（已验证）

```sh
# 终端 1：桥注册到真实 state 目录
./target/debug/pi-bridge --project ~/somerepo
# 终端 2：dev 桌面以 reuse 模式启动（收编桥而不 spawn opencode）
cd ../opencode-rune && OPENCODE_DESKTOP_REUSE_SERVER=1 cargo run --profile dev-fast -p opencode-desktop --no-default-features --features knobs
```

实测结果（2026-11-30）：桌面与桥建立 2 条 TCP（SSE + REST），项目选择器显示桥暴露的项目，composer 就绪，无错误遮罩；桥停机后注册自动还原。

## 上游同步角色

opencode-rune 目录保持 `git diff origin/dev` 恒为空（零侵入）；本桥是唯一 pi 适配面。
上游更新后跑 `scripts/contract-check.py`：绿灯 = 适配仍成立；红灯 = 按 `../docs/pi-adaptation-plan.md` §4.4 处理。
