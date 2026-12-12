#!/usr/bin/env bash
# 构建并启动 ffmpegfreeui-rs 图形界面（本机 X11 + 软件 Vulkan/llvmpipe）。
#
# 用法：scripts/run.sh [ffmpegfreeui-rs 启动参数...]
# 例：  scripts/run.sh --page start
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export DISPLAY="${DISPLAY:-:0}"

"$ROOT/scripts/cargo.sh" build -p ffmpegfreeui-rs-app

BIN="$ROOT/target/debug/ffmpegfreeui-rs"
[ -x "$BIN" ] || {
  printf '[run.sh][错误] 未找到可执行文件：%s\n' "$BIN" >&2
  exit 1
}
exec "$BIN" "$@"
