#!/bin/bash
# opencode-pi — 一键启动 pi-bridge + opencode-rune 桌面
#
# 流程：清场 → 启动桥 → 等注册就绪 → 启动桌面收编。
# 桌面关闭后桥在空闲宽限期（默认 120s）后自动退出。

set -euo pipefail

PI_BRIDGE_BIN="${PI_BRIDGE_BIN:-/usr/bin/pi-bridge}"
DESKTOP_BIN="${DESKTOP_BIN:-/usr/bin/opencode-desktop}"
PROJECT="${1:-$HOME}"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
SERVICE="$STATE_DIR/opencode/service.json"
BRIDGE_LOG="$STATE_DIR/opencode/pi-bridge.log"

log() { echo "opencode-pi: $*" >&2; }

# 0. 清场：杀掉所有竞争的 opencode serve（含 .exe）和已有桥实例，
#    保证 service.json 无争夺、桥注册无冲突。
for pat in 'opencode(\.exe)? serve' 'pi-bridge --project'; do
    if pgrep -f "$pat" >/dev/null 2>&1; then
        log "清理已有进程: $pat"
        pkill -f "$pat" 2>/dev/null || true
    fi
done
# 等被杀的进程真正消失（kill -9 后短暂僵尸会让桥的活进程检测误判）
for _ in $(seq 1 20); do
    pgrep -f 'opencode(\.exe)? serve' >/dev/null 2>&1 || pgrep -f 'pi-bridge --project' >/dev/null 2>&1 || break
    sleep 0.25
done

# 1. 启动 pi-bridge 并等待就绪
log "启动 pi-bridge（项目: $PROJECT）…"
mkdir -p "$STATE_DIR/opencode" "$(dirname "$SERVICE")"
rm -f "$BRIDGE_LOG"
# setsid 是 Linux 的；macOS 用 nohup 即可让桥脱离终端存活。
if command -v setsid >/dev/null 2>&1; then
    setsid nohup "$PI_BRIDGE_BIN" --project "$PROJECT"         --session-dir "${XDG_STATE_HOME:-$HOME/.local/state}/pi-bridge/sessions"         > "$BRIDGE_LOG" 2>&1 < /dev/null &
else
    nohup "$PI_BRIDGE_BIN" --project "$PROJECT"         --session-dir "${XDG_STATE_HOME:-$HOME/.local/state}/pi-bridge/sessions"         > "$BRIDGE_LOG" 2>&1 < /dev/null &
fi
BRIDGE_PID=$!

for _ in $(seq 1 50); do
    grep -q 'PI-BRIDGE-READY' "$BRIDGE_LOG" 2>/dev/null && break
    kill -0 "$BRIDGE_PID" 2>/dev/null || { log "错误：pi-bridge 启动失败"; tail -5 "$BRIDGE_LOG" >&2; exit 1; }
    sleep 0.2
done
if ! grep -q 'PI-BRIDGE-READY' "$BRIDGE_LOG" 2>/dev/null; then
    log "错误：pi-bridge 就绪超时"; tail -5 "$BRIDGE_LOG" >&2; exit 1
fi

# 2. 等注册生效：service.json 必须指向本桥且 /api/info 可达。
#    （桥的 register() 在启动时写入；若曾被抢占，keep_registered 每 5s 重写。）
for _ in $(seq 1 30); do
    if python3 - "$SERVICE" <<'PY' 2>/dev/null
import json, sys, urllib.request
try:
    d = json.load(open(sys.argv[1]))
    if not str(d.get("version", "")).startswith("pi-bridge"):
        sys.exit(1)
    url = d.get("url", "").rstrip("/")
    with urllib.request.urlopen(urllib.request.Request(url + "/api/info"), timeout=2) as r:
        sys.exit(0 if str(json.loads(r.read()).get("version", "")).startswith("pi-bridge") else 1)
except Exception:
    sys.exit(1)
PY
    then
        break
    fi
    sleep 0.5
done

if ! python3 - "$SERVICE" <<'PY' 2>/dev/null
import json, sys, urllib.request
try:
    d = json.load(open(sys.argv[1]))
    if not str(d.get("version", "")).startswith("pi-bridge"):
        sys.exit(1)
    url = d.get("url", "").rstrip("/")
    with urllib.request.urlopen(urllib.request.Request(url + "/api/info"), timeout=2) as r:
        sys.exit(0 if str(json.loads(r.read()).get("version", "")).startswith("pi-bridge") else 1)
except Exception:
    sys.exit(1)
PY
then
    log "警告：service.json 未指向 pi-bridge，桌面可能连到错误服务器"
fi

# 3. 启动 opencode-rune 桌面（REUSE_SERVER=1 收编桥）。
#    桌面退出后，桥在空闲宽限期（--idle-shutdown，默认 120s）后自动退出。
log "启动 opencode-rune 桌面…"
exec env OPENCODE_DESKTOP_REUSE_SERVER=1 "$DESKTOP_BIN" "$@"
