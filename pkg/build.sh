#!/bin/bash
# 准备打包二进制并构建 Arch 包
set -euo pipefail

# 本脚本在 pi-bridge/pkg/ 内
PKG="$(cd "$(dirname "$0")" && pwd)"
OPEN_PI="$(dirname "$(dirname "$PKG")")"
mkdir -p "$PKG/bin"

echo "==> 1/4 pi-bridge release"
cd "$(dirname "$PKG")"
cargo build --release
cp target/release/pi-bridge "$PKG/bin/"

echo "==> 2/4 opencode-rune release-thin（若未构建则跳过，用 dev-fast）"
cd "$OPEN_PI/opencode-rune"
if [ -f target/release-thin/opencode-desktop ]; then
    cp target/release-thin/opencode-desktop "$PKG/bin/"
    echo "    使用 release-thin"
elif [ -f target/dev-fast/opencode-desktop ]; then
    cp target/dev-fast/opencode-desktop "$PKG/bin/"
    echo "    使用 dev-fast（release-thin 未就绪）"
else
    echo "    错误：无可用二进制，先构建 opencode-rune" >&2
    exit 1
fi

echo "==> 3/4 图标、扩展与许可"
mkdir -p "$PKG/bin/extensions"
cp "$PKG"/../extension/*.js "$PKG/bin/extensions/"
for size in 16 22 24 32 48 64 128 256; do
    src="$OPEN_PI/opencode-rune/apps/desktop/assets/icon/linux/$size.png"
    [ -f "$src" ] && cp "$src" "$PKG/bin/icon-$size.png"
done
cp "$OPEN_PI/pi-bridge/LICENSE" "$PKG/"

echo "==> 4/4 makepkg"
cd "$PKG"
makepkg -f --noconfirm

echo "==> 完成："
ls -lh "$PKG"/*.pkg.tar.zst
