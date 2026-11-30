#!/usr/bin/env bash
# 干净重启 pi-bridge + opencode-rune 桌面（dev 构建，reuse 模式收编桥）。
# 杀干净三类进程再启动，避免桌面 spawn 自己的 opencode serve 抢注 service.json 造成闪屏。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

ps aux | grep -E 'target/debug/pi-bridge|target/dev-fast/opencode-desktop|opencode\.exe serve' \
  | grep -v grep | awk '{print $2}' | while read -r p; do kill -9 "$p" 2>/dev/null || true; done
sleep 1
rm -f ~/.local/state/opencode/service.json ~/.local/state/opencode/service.json.pi-bridge-bak

cd "$ROOT/pi-bridge"
PI_BRIDGE_LOG=1 setsid nohup ./target/debug/pi-bridge \
  --project "$ROOT" \
  --session-dir /tmp/pib-sessions \
  --pi-bin /home/xiyeming/.local/share/mise/installs/pi/latest/pi/pi \
  > /tmp/pib-out.log 2> /tmp/pib-err.log < /dev/null &
sleep 3

cd "$ROOT/opencode-rune"
OPENCODE_DESKTOP_REUSE_SERVER=1 setsid nohup ./target/dev-fast/opencode-desktop \
  > /tmp/rune-desktop.log 2>&1 < /dev/null &
sleep 12
echo "bridge: $(head -1 /tmp/pib-out.log)"
echo "desktop spawn 次数: $(grep -icE 'background service' /tmp/rune-desktop.log || true) (应 0)"
