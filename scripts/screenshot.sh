#!/usr/bin/env bash
# 启动 GUI 并在首帧后自动截图（wgpu 的 ctx.request_screenshot，保存 PNG 后关闭窗口）。
#
# 用法：
#   scripts/screenshot.sh [输出 PNG 路径] [ffmpegfreeui-rs 启动参数...]
#   scripts/screenshot.sh --all [输出目录]     # 批量截图页面矩阵（默认 artifacts/screenshots）
#   scripts/screenshot.sh --list               # 列出可截图的页面 id 后退出
#
# 例：
#   DISPLAY=:0 scripts/screenshot.sh docs/screenshots/smoke.png
#   scripts/screenshot.sh docs/screenshots/start.png --page start
#   scripts/screenshot.sh --all docs/screenshots
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export DISPLAY="${DISPLAY:-:0}"

# 批量截图矩阵使用的页面 id（主页面 + 参数面板/设置/工具子页 + 调试 demo 页）。
# `--page` 支持 `preset-panel/<sub>`、`settings/<sub>`、`tools/<sub>` 形式。
# `preset-panel/stream-selector` 是可视化媒体流选择器窗口（app 注入多轨演示数据，
# 与 `preset-panel/stream-control` 页面同屏截图；手动截图也可设 FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1）。
# 页面 id 与文档截图规范文件名（docs/screenshots 命名约定：page-*/param-*/settings-*/tools-*；
# queue-log / queue-view-params 为不可路由窗口的截图钩子，由 --page 注入演示数据后截图）。
# 两数组按下标一一对应。
PAGE_IDS=(
  start
  queue
  queue-log
  queue-view-params
  prepare
  prepare-demo
  preset-panel/overview
  preset-panel/manager
  preset-panel/output
  preset-panel/decode
  preset-panel/video-encoder
  preset-panel/frame
  preset-panel/quality
  preset-panel/color
  preset-panel/audio
  preset-panel/clip
  preset-panel/filter-order
  preset-panel/custom-args
  preset-panel/stream-control
  preset-panel/stream-selector
  preset-panel/extras
  preset-panel/frame-server
  probe
  player
  monitor
  tools
  tools/concat
  tools/mux
  tools/extract
  tools/quality
  tools/bitrate
  tools/whisper
  settings
  settings/ffmpeg-versions
  settings/queue-recovery
  settings/interface
  settings/behavior
  settings/schedule
  settings/advanced
  about
  widgets-demo
  widgets-demo-overlay
)

PAGE_FILES=(
  page-start
  page-queue
  queue-log
  queue-view-params
  page-prepare
  page-prepare-demo
  param-overview
  param-manager
  param-output
  param-decode
  param-video-encoder
  param-frame
  param-quality
  param-color
  param-audio
  param-clip
  param-filter-order
  param-custom-args
  param-stream-control
  param-stream-selector
  param-extras
  param-frame-server
  page-probe
  page-player
  page-monitor
  page-tools
  tools-concat
  tools-mux
  tools-extract
  tools-quality
  tools-bitrate
  tools-whisper
  page-settings
  settings-ffmpeg-versions
  settings-queue-recovery
  settings-interface
  settings-behavior
  settings-schedule
  settings-advanced
  page-about
  page-widgets-demo
  page-overlay-demo
)

build_app() {
  "$ROOT/scripts/cargo.sh" build -p ffmpegfreeui-rs-app
  BIN="$ROOT/target/debug/ffmpegfreeui-rs"
  [ -x "$BIN" ] || {
    printf '[screenshot][错误] 未找到可执行文件：%s\n' "$BIN" >&2
    exit 1
  }
}

# 截图单页（内部函数）。
shoot() {
  local out="$1"
  shift
  mkdir -p "$(dirname "$out")"
  "$BIN" --screenshot "$out" "$@"
  [ -s "$out" ] || {
    printf '[screenshot][错误] 截图未生成：%s\n' "$out" >&2
    exit 1
  }
  printf '[screenshot] 已保存：%s\n' "$out"
}

case "${1:-}" in
  --list)
    for index in "${!PAGE_IDS[@]}"; do
      printf '%-28s -> %s.png\n' "${PAGE_IDS[$index]}" "${PAGE_FILES[$index]}"
    done
    exit 0
    ;;
  --all)
    OUT_DIR="${2:-$ROOT/artifacts/screenshots}"
    shift 2 || true
    build_app
    mkdir -p "$OUT_DIR"
    for index in "${!PAGE_IDS[@]}"; do
      page="${PAGE_IDS[$index]}"
      name="${PAGE_FILES[$index]}"
      shoot "$OUT_DIR/$name.png" --page "$page"
    done
    printf '[screenshot] 批量截图完成：%s（%d 张）\n' "$OUT_DIR" "${#PAGE_IDS[@]}"
    exit 0
    ;;
esac

OUT="${1:-$ROOT/docs/screenshots/smoke.png}"
shift || true
build_app
shoot "$OUT" "$@"
