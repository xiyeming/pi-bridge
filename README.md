# pi-bridge

OpenCode-Server-API 兼容桥，后端驱动 [pi](https://github.com/badlogic/pi-mono) 编码代理（`pi --mode rpc`）。
让 opencode-rune 桌面端**零改动**地以 pi 为 agent 引擎。

```
opencode-rune 桌面/Web ──(REST + SSE /api/event)──▶ pi-bridge ──(JSONL stdin/stdout)──▶ pi --mode rpc
```

## 状态

- **M0（当前）— 连接面**：桌面通过 `service.json` 自动发现本桥；`/api/info`、`/api/event`（`server.connected` 握手 + 10s 心跳）、project/location、空会话列表、Basic 认证、未实现端点 404 优雅降级。契约自测 25/25。
- **M1 — 聊天闭环**（进行中目标）：session CRUD + `POST …/prompt` → pi `prompt`，SSE 事件翻译（text/reasoning/tool/step/execution）。
- **M2+**：权限审批（桥扩展拦截 `tool_call`）、fs、compact、fork、pty、MCP（见 `../docs/pi-adaptation-plan.md`）。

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

## 上游同步角色

opencode-rune 目录保持 `git diff origin/dev` 恒为空（零侵入）；本桥是唯一 pi 适配面。
上游更新后跑 `scripts/contract-check.py`：绿灯 = 适配仍成立；红灯 = 按 `../docs/pi-adaptation-plan.md` §4.4 处理。
