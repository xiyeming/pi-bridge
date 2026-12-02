#!/bin/bash
# opencode-pi — 一键启动 pi-bridge + opencode-rune 桌面（可选并存官方 opencode 后端）
#
# 流程：清场 → [可选] 启动官方 opencode serve → 启动桥 → 等注册就绪 → 启动桌面收编。
# 桌面关闭后桥在空闲宽限期（默认 120s）后自动退出。
#
# 双后端（docs/dual-backend-plan.md）：默认并存启动官方 opencode serve，
# 固定端口+固定密码（不注册 service.json，不参与收编），桌面添加一次后永久并存。
#   opencode-pi [项目目录]              双后端（默认）
#   opencode-pi --no-opencode           仅 pi 后端
#   OPENCODE_PI_WITH_OPENCODE=0         同上（环境变量）

set -euo pipefail

PI_BRIDGE_BIN="${PI_BRIDGE_BIN:-/usr/bin/pi-bridge}"
DESKTOP_BIN="${DESKTOP_BIN:-/usr/bin/opencode-desktop}"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
SERVICE="$STATE_DIR/opencode/service.json"
BRIDGE_LOG="$STATE_DIR/opencode/pi-bridge.log"
BACKEND_ENV="$STATE_DIR/opencode/opencode-backend.env"
BACKEND_LOG="$STATE_DIR/opencode/opencode-serve.log"

WITH_OPENCODE="${OPENCODE_PI_WITH_OPENCODE:-1}"
PROJECT="$HOME"
for arg in "$@"; do
    case "$arg" in
        --with-opencode) WITH_OPENCODE=1 ;;
        --no-opencode) WITH_OPENCODE=0 ;;
        -h|--help)
            echo "用法: opencode-pi [--no-opencode] [项目目录]" >&2
            echo "  默认并存启动官方 opencode serve（桌面双后端自由切换）；" >&2
            echo "  --no-opencode  仅 pi 后端" >&2
            exit 0 ;;
        *) PROJECT="$arg" ;;
    esac
done

log() { echo "opencode-pi: $*" >&2; }

# 0. 清场：杀掉竞争的桥实例，保证 service.json 无争夺。
#    官方 opencode serve 只在未启用双后端时清理（启用时它是受管并存实例）。
PATTERNS=('pi-bridge --project')
[ "$WITH_OPENCODE" = "1" ] || PATTERNS+=('opencode(\.exe)? serve')
for pat in "${PATTERNS[@]}"; do
    if pgrep -f "$pat" >/dev/null 2>&1; then
        log "清理已有进程: $pat"
        pkill -f "$pat" 2>/dev/null || true
    fi
done
# 等被杀的进程真正消失（kill -9 后短暂僵尸会让桥的活进程检测误判）
for _ in $(seq 1 20); do
    alive=0
    for pat in "${PATTERNS[@]}"; do
        pgrep -f "$pat" >/dev/null 2>&1 && alive=1
    done
    [ "$alive" = "0" ] && break
    sleep 0.25
done

# 0.5 双后端：启动官方 opencode serve（固定端口 + 固定密码，不注册 service.json）
if [ "$WITH_OPENCODE" = "1" ]; then
    if ! command -v opencode >/dev/null 2>&1; then
        log "警告：未找到 opencode CLI，跳过双后端（mise/npm 安装后重试）"
    else
        mkdir -p "$STATE_DIR/opencode"
        # 密码与端口持久化：桌面保存的服务器条目跨重启有效。
        if [ ! -f "$BACKEND_ENV" ]; then
            umask 077
            printf 'OPENCODE_BACKEND_PORT=%s\nOPENCODE_BACKEND_PASSWORD=%s\n' \
                "4096" "$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')" > "$BACKEND_ENV"
            log "已生成双后端凭据: $BACKEND_ENV"
        fi
        # shellcheck disable=SC1090
        . "$BACKEND_ENV"
        BACKEND_URL="http://127.0.0.1:${OPENCODE_BACKEND_PORT}"
        backend_ok() {
            curl -sf -m 2 -u "opencode:${OPENCODE_BACKEND_PASSWORD}" "$BACKEND_URL/api/info" >/dev/null 2>&1
        }
        if backend_ok; then
            log "官方 opencode serve 已在运行（$BACKEND_URL），直接复用"
        else
            if curl -sf -m 2 "$BACKEND_URL/api/info" >/dev/null 2>&1 || pgrep -f "opencode serve.*${OPENCODE_BACKEND_PORT}" >/dev/null 2>&1; then
                log "警告：端口 ${OPENCODE_BACKEND_PORT} 被其他实例占用且凭据不符，双后端跳过"
            else
                log "启动官方 opencode serve（$BACKEND_URL）…"
                if command -v setsid >/dev/null 2>&1; then
                    setsid nohup env OPENCODE_SERVER_PASSWORD="$OPENCODE_BACKEND_PASSWORD" \
                        opencode serve --hostname 127.0.0.1 --port "$OPENCODE_BACKEND_PORT" \
                        > "$BACKEND_LOG" 2>&1 < /dev/null &
                else
                    nohup env OPENCODE_SERVER_PASSWORD="$OPENCODE_BACKEND_PASSWORD" \
                        opencode serve --hostname 127.0.0.1 --port "$OPENCODE_BACKEND_PORT" \
                        > "$BACKEND_LOG" 2>&1 < /dev/null &
                fi
                for _ in $(seq 1 40); do backend_ok && break; sleep 0.5; done
                backend_ok || log "警告：官方 serve 就绪超时（日志: $BACKEND_LOG），双后端暂不可用"
            fi
        fi
        if backend_ok; then
            log "双后端就绪。桌面添加一次：Settings › Servers › Add server"
            log "  地址: $BACKEND_URL"
            log "  密码: $OPENCODE_BACKEND_PASSWORD"
        fi
    fi
fi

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
# 只把非本脚本开关的参数透传给桌面。
DESKTOP_ARGS=()
for arg in "$@"; do
    case "$arg" in
        --with-opencode|--no-opencode) ;;
        *) DESKTOP_ARGS+=("$arg") ;;
    esac
done
exec env OPENCODE_DESKTOP_REUSE_SERVER=1 "$DESKTOP_BIN" ${DESKTOP_ARGS:+"${DESKTOP_ARGS[@]}"}
