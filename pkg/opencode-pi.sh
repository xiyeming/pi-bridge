#!/bin/bash
# opencode-pi — 一键启动 pi-bridge + opencode-rune 桌面
#
# pi-bridge 注册到 OpenCode 的 service.json，桌面以 REUSE_SERVER=1 收编它。
# 已在运行的实例会被复用（不重复启动）。

set -euo pipefail

PI_BRIDGE_BIN="${PI_BRIDGE_BIN:-/usr/bin/pi-bridge}"
DESKTOP_BIN="${DESKTOP_BIN:-/usr/bin/opencode-desktop}"
PROJECT="${1:-$HOME}"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
SERVICE="$STATE_DIR/opencode/service.json"
READY_FILE="$STATE_DIR/opencode/pi-bridge.ready"

log() { echo "opencode-pi: $*" >&2; }

# 0. 竞争服务器清理：官方 opencode serve 在运行会抢注 service.json，
#    导致桌面连到官方服务器而非 pi-bridge。
if pgrep -f 'opencode serve' >/dev/null 2>&1; then
    log "发现官方 opencode serve，终止以避免服务器竞争"
    pkill -f 'opencode serve' 2>/dev/null || true
    sleep 1
fi

# 1. pi-bridge：已在运行则复用，否则启动并等待 READY
if ! pgrep -f 'pi-bridge --project' >/dev/null 2>&1; then
    log "启动 pi-bridge（项目: $PROJECT）…"
    mkdir -p "$STATE_DIR/opencode"
    rm -f "$READY_FILE"
    setsid nohup "$PI_BRIDGE_BIN" --project "$PROJECT"         > "$STATE_DIR/opencode/pi-bridge.log" 2>&1 < /dev/null &
    for _ in $(seq 1 50); do
        grep -q 'PI-BRIDGE-READY' "$STATE_DIR/opencode/pi-bridge.log" 2>/dev/null && break
        sleep 0.2
    done
fi

# 2. 注册校验：service.json 必须指向本桥（官方 serve 会抢注覆盖）。
#    校验方式：service.json 的 version 以 pi-bridge 开头即视为 ours；
#    否则重启桥（其 keep_registered 每 5s 重写注册）并等注册生效。
ASSERT="$STATE_DIR/opencode/.pi-bridge-assert"
rm -f "$ASSERT"
BRIDGE_PID=$(pgrep -f 'pi-bridge --project' | head -1)
if [ -z "$BRIDGE_PID" ]; then
    log "错误：pi-bridge 未运行"
    exit 1
fi
python3 - "$SERVICE" "$ASSERT" <<'PY'
import json, os, sys, urllib.request
service, assert_path = sys.argv[1], sys.argv[2]
verdict = "STALE"
try:
    d = json.load(open(service))
    url = d.get("url", "")
    req = urllib.request.Request(url.rstrip("/") + "/api/info")
    with urllib.request.urlopen(req, timeout=3) as r:
        version = json.loads(r.read()).get("version", "")
    verdict = "OK" if str(version).startswith("pi-bridge") else "STALE"
except Exception:
    verdict = "STALE"
open(assert_path, "w").write(verdict)
PY
if [ "$(cat "$ASSERT" 2>/dev/null)" = "STALE" ]; then
    log "service.json 被抢占或失效，重启 pi-bridge 以重新注册"
    pkill -f 'pi-bridge --project' 2>/dev/null || true
    sleep 1
    setsid nohup "$PI_BRIDGE_BIN" --project "$PROJECT"         --session-dir "${XDG_STATE_HOME:-$HOME/.local/state}/pi-bridge/sessions"         > /tmp/pib-out.log 2> /tmp/pib-err.log < /dev/null &
    for _ in $(seq 1 50); do
        grep -q 'PI-BRIDGE-READY' /tmp/pib-out.log 2>/dev/null && break
        sleep 0.2
    done
fi

# 3. opencode-rune 桌面：REUSE_SERVER=1 收编桥
log "启动 opencode-rune 桌面…"
exec env OPENCODE_DESKTOP_REUSE_SERVER=1 "$DESKTOP_BIN" "$@"
