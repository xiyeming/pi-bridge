# 双后端自由切换方案（pi ↔ opencode）

> 结论：**桌面原生支持多服务器**，无需任何桌面改动。让 pi-bridge 与官方
> `opencode serve` 并存运行、双双登记进桌面即可——"切换"就是选择会话属于哪个后端，
> 标签级并存。需要改的只有启动器（消除三处互相残杀）+ 一次性手动添加。

## 一、桌面原生能力（源码实证）

| 能力 | 出处 |
|---|---|
| 多服务器注册表："a server is added to the app, not switched to by a…"——服务器添加到应用级列表，全窗口共享 | `apps/desktop/src/workspace/servers/mod.rs:5` |
| **Add server 对话框**：配对链接 或 地址+密码+可选名称 | `apps/desktop/src/workspace/servers/dialog.rs:2`（`url`/`password` TextEdit） |
| Settings › Servers 页：每服务器健康状态、连接信息、偏好设置、行菜单 | `features/settings/src/pages/servers.rs` |
| Home 跨服务器聚合会话；会话/标签各自归属一个服务器 | `features/projects`（"Home across servers"） |
| sidecar 启动逻辑：探测 service.json → 收编活服务（pi-bridge）；无才自 spawn 官方 opencode | `crates/opencode-servers/src/sidecar/mod.rs:6-8` |

所以目标形态：

```
opencode-rune 桌面
├── 服务器 A: pi-bridge（127.0.0.1:动态端口）── service.json 自动收编 ──→ pi
└── 服务器 B: opencode serve（127.0.0.1:固定端口）── 手动添加一次 ────→ 官方 agent
```

Home 里两个服务器的会话并列；新建会话时选服务器；两个后端的会话可以在标签间并存。
**这就是"自由切换"**——不需要重启、不需要改配置，会话级选择后端。

## 二、现状的三处冲突（必须消除）

| 冲突 | 现状 | 解法 |
|---|---|---|
| **启动器清场** | `opencode-pi.sh` 启动时 `pkill -f 'opencode(\.exe)? serve'`——官方服务必被杀 | 移除该 pkill（或仅在没有 `--with-opencode` 时清理） |
| **service.json 争夺** | 官方 `opencode serve --service` 也写 `~/.local/state/opencode/service.json`，与桥的注册看门狗互抢（实测发生过） | 官方服务**不带 `--service`** 运行：不注册、不参与收编，桌面经手动添加的 URL+密码直连。服务器条目持久化在桌面 sqlite，一次添加永久有效 |
| **端口/密码漂移** | 桥用随机端口+随机密码（适合收编，不适合手动添加） | 官方服务用**固定端口**（如 4096）+ **固定密码**（首次启动生成，存 `$XDG_STATE_HOME/opencode/opencode-backend.env`，重启复用）——桌面保存的连接永不失效 |

## 三、实施清单

### 1. 启动器改造（`opencode-pi.sh`，~40 行）——已实施，默认并存

> 2026-12-02 起双后端为**默认行为**（`--no-opencode` / `OPENCODE_PI_WITH_OPENCODE=0` 退出）。

```bash
# 新开关：--with-opencode（或环境变量 OPENCODE_PI_WITH_OPENCODE=1）
# 1) 清场不再杀官方 serve（只清 pi-bridge 竞争实例）
# 2) 生成/复用固定密码 → $STATE_DIR/opencode/opencode-backend.env
# 3) 启动官方服务（如果用户启用）：
#    OPENCODE_SERVER_PASSWORD=<固定密码> opencode serve --hostname 127.0.0.1 --port 4096
# 4) 照常启动 pi-bridge（service.json 收编链路不变）
```

### 2. 一次性手动配置（用户操作，10 秒）

桌面 Settings › Servers › Add server → 填 `http://127.0.0.1:4096` + 密码（启动器
打印一次/写入 env 文件）。此后永久有效。

### 3. 文档

README 加「双后端切换」章节：架构图、启用方法、注意事项。

## 四、注意事项与边界

1. **会话不跨后端迁移**：pi 会话与 opencode 会话各自独立存储（`~/.local/state/pi-bridge/sessions` vs opencode 自己的存储）。"切换"= 为不同任务选不同后端，或并行使用。
2. **模型配置独立**：官方 opencode 用它自己的 `opencode.json`/auth；pi 用 `~/.pi/agent/`。两边的供应商/模型互不影响。
3. **内存开销**：两个后端常驻（pi 子进程按会话惰性拉起，opencode serve 单进程）。
4. **sidecar 行为不变**：桌面依然收编桥的注册（主服务器体验不变）；官方服务只是"另一个已保存的服务器"。
5. **不选桥内代理方案**（桥转发到真 opencode）：多一层无价值间接、流式语义损耗、双份故障域。
6. **不选互斥切换方案**（启动器二选一）：需要重启才算不上"自由"。

## 五、工作量

| 项 | 量 |
|---|---|
| 启动器（清场豁免 + 官方服务拉起 + 密码持久化） | ~40 行 shell |
| README 双后端章节 | ~30 行 |
| 桌面 / 桥代码 | **0 行**（全部原生能力） |

半日内完成。可选加分项：启动器首次带 `--with-opencode` 启动时，把连接信息
（URL+密码）打印成醒目的"Add server 引导"。
