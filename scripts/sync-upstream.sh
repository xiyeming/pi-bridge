#!/bin/bash
# sync-upstream.sh — 合并 opencode-rune 上游并保证不乱码
#
# 规则：合并上游后，把 rune pin 强制回到 GOOD_REV（无 CJK 乱码的 rev）。
# rune issue #3085（text 重构引入的 glyph 渲染缺陷）修复后，
# 用 --keep-pin 跟进上游的新 rev 实测，不乱码则更新 GOOD_REV。
#
# 用法:
#   scripts/sync-upstream.sh            # 合并上游 + 强制 pin 回 GOOD_REV
#   scripts/sync-upstream.sh --keep-pin # 只合并，保留上游 pin（用于测试新 rev 是否修好）

set -euo pipefail

# rune#3085（CJK glyph 乱码）已于 13c24067 前修复，之后的 rev 都无乱码风险 →
# 默认跟随上游 pin。仅当未来又乱码（回归）时，用 --pin-good 强制回退到最后验证点：
#   8705dbea5c4a9adfd65772ea768e14fc0dda45ef（bisect 验证的无乱码回退点）
GOOD_REV="8705dbea5c4a9adfd65772ea768e14fc0dda45ef"

# 先解析自身仓库根（脚本随后会 cd 进 opencode-rune，届时相对 $0 会解析错位，
# 曾把 UPSTREAM 写进 opencode-rune 树里）。
BRIDGE_REPO="$(cd "$(dirname "$0")/.." && pwd)"
RUNE="$(cd "$BRIDGE_REPO/.." && pwd)/opencode-rune"
cd "$RUNE"

# 默认跟随上游 pin（rune#3085 已修，新 rev 安全）。--pin-good 时强制 GOOD_REV（回归兜底）。
FORCE_PIN=0
[ "${1:-}" = "--pin-good" ] && FORCE_PIN=1

echo "==> 1/5 fetch 上游"
git fetch origin

if ! git rev-list --count dev..origin/dev | grep -qv '^0$'; then
    echo "上游无新提交"
else
    echo "==> 2/5 stash 树内 PI-PATCH → 合并 → 恢复"
    git stash push -m "PI-PATCHes" >/dev/null 2>&1 || true
    git merge --ff-only origin/dev
    git stash pop >/dev/null 2>&1 || true
fi

if [ "$FORCE_PIN" = "1" ]; then
    echo "==> 3/5 --pin-good：强制 rune pin = $GOOD_REV（乱码回归兜底）"
    sed -i "/anomalyco\/rune/ s/rev = \"[a-f0-9]\{40\}\"/rev = \"$GOOD_REV\"/g" Cargo.toml Cargo.lock
    grep -c "$GOOD_REV" Cargo.toml | xargs echo "    已固定 rev 处数:"
else
    echo "==> 3/5 跟随上游 pin（rune#3085 已修，新 rev 无乱码风险）"
fi

echo "==> 4/5 树内 PI-PATCH 状态:"
git status --short | head -5 || echo "    （干净）"

# 方案文档副本同步（工作区 docs/ 是权威，仓库副本随 git 分发）
PLAN_SRC="$(cd "$RUNE/.." && pwd)/docs/pi-adaptation-plan.md"
PLAN_DST="$(cd "$RUNE/.." && pwd)/pi-bridge/docs/pi-adaptation-plan.md"
if [ -f "$PLAN_SRC" ] && [ -f "$PLAN_DST" ] && ! cmp -s "$PLAN_SRC" "$PLAN_DST"; then
    cp "$PLAN_SRC" "$PLAN_DST"
    echo "==> 已同步方案文档副本 → pi-bridge/docs/pi-adaptation-plan.md"
fi

# 记录本次同步点（.github/workflows/upstream-radar.yml 以它为基准监测上游新提交）
SYNCED_REV=$(git -C "$RUNE" rev-parse HEAD)
echo "$SYNCED_REV" > "$BRIDGE_REPO/UPSTREAM"
echo "==> 已记录同步点 → pi-bridge/UPSTREAM ($SYNCED_REV)"

echo "==> 5/5 完成。下一步："
echo "    cargo build --profile release-thin -p opencode-desktop --no-default-features --features knobs"
echo "    （然后 pkg/build.sh 重新打包）"
