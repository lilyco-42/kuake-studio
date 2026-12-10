#!/usr/bin/env bash
# 注册 kuake:// 协议（Linux 用户级，无需 root）。
# 用法：./register-protocol.sh [可执行文件绝对路径]
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
target="${1:-$(command -v kuake-studio || true)}"
[ -n "$target" ] || { echo "找不到 kuake-studio，请把可执行文件路径作为参数传入" >&2; exit 1; }
[ -x "$target" ] || { echo "不是可执行文件：$target" >&2; exit 1; }

apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
mkdir -p "$apps"
sed "s|^Exec=.*|Exec=$target %u|" "$here/kuake-handler.desktop" > "$apps/kuake-handler.desktop"
chmod 644 "$apps/kuake-handler.desktop"

mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}"
update-desktop-database "$apps" 2>/dev/null || true
xdg-mime default kuake-handler.desktop x-scheme-handler/kuake
echo "✓ 已注册：kuake:// → $target"
echo "  验证：xdg-mime query default x-scheme-handler/kuake"
