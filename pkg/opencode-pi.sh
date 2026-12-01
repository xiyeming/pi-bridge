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
READY_FILE="$STATE_DIR/opencode/pi-bridge.ready"

log() { echo "opencode-pi: $*" >&2; }

# 1. pi-bridge：已在运行则复用，否则启动并等待 READY
if pgrep -f 'pi-bridge --project' >/dev/null 2>&1; then
    log "pi-bridge 已在运行，复用"
else
    log "启动 pi-bridge（项目: $PROJECT）…"
    mkdir -p "$STATE_DIR/opencode"
    rm -f "$READY_FILE"
    mkdir -p "${XDG_STATE_HOME:-$HOME/.local/state}/pi-bridge/sessions"
    setsid nohup "$PI_BRIDGE_BIN" --project "$PROJECT" \
        --session-dir "${XDG_STATE_HOME:-$HOME/.local/state}/pi-bridge/sessions" \
        > "$STATE_DIR/opencode/pi-bridge.log" 2>&1 < /dev/null &
    # 等待 READY（stdout 被重定向到日志，从日志读）
    for _ in $(seq 1 50); do
        if grep -q 'PI-BRIDGE-READY' "$STATE_DIR/opencode/pi-bridge.log" 2>/dev/null; then
            break
        fi
        sleep 0.2
    done
    if ! grep -q 'PI-BRIDGE-READY' "$STATE_DIR/opencode/pi-bridge.log" 2>/dev/null; then
        log "错误：pi-bridge 启动超时，日志："
        tail -5 "$STATE_DIR/opencode/pi-bridge.log" >&2
        exit 1
    fi
    log "pi-bridge 就绪"
fi

# 2. opencode-rune 桌面：REUSE_SERVER=1 收编桥
log "启动 opencode-rune 桌面…"
exec env OPENCODE_DESKTOP_REUSE_SERVER=1 "$DESKTOP_BIN" "$@"
