#!/usr/bin/env bash
# 缩放矩阵截图：{0.75, 1.25, 2.0} × 6 页面 × {深色, 浅色} = 36 张 PNG。
#
# 命名沿用既有 dpi150-* 约定；`dpiNNN` 表示 UI 缩放百分比（不是系统 DPI）。
# 每张图使用独立数据目录（Settings.json 写 theme/scale），不读取用户数据目录；
# 窗口大小来自 FFMPEGFREEUI_RS_SCREENSHOT_SIZE（winit 逻辑点；截图模式不自动缩放）：
#   - 0.75 → 1600x1000（有效逻辑约 2133×1333）
#   - 1.25 → 1600x1000（有效逻辑 1280×800）
#   - 2.00 → 1920x1080（有效逻辑 960×540，对齐矩阵 B 压缩下限）
#
# 产物默认写到 gitignore 的 artifacts/ 下，不写 docs/screenshots；
# 若显式把输出目录指向 docs/ 会被拒绝。
#
# 用法：
#   scripts/screenshot-scale-matrix.sh [输出目录]   # 生成 36 张缩放矩阵图（默认 artifacts/screenshot-scale-matrix）
#   scripts/screenshot-scale-matrix.sh --dry-run    # 只打印 36 条计划（文件名/页面/缩放/主题/窗口）
#   scripts/screenshot-scale-matrix.sh --help
#
# 环境变量（可选）：
#   FFMPEGFREEUI_RS_BACKEND=x11|wayland|auto   窗口后端（默认 x11；与本矩阵校验环境一致）
#   WINIT_X11_SCALE_FACTOR=<数值>              X11 像素倍率（默认 1.44，复现既有 150% 基线口径）
#   FFMPEGFREEUI_RS_SCREENSHOT_TIMEOUT=<秒>     单张超时（默认 180）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# 页面 id 与输出文件后缀（与既有 150% 截图清单一致；页面 id 供 `--page` 使用）。
PAGE_IDS=(start queue preset-panel/quality settings tools/quality monitor)
PAGE_NAMES=(start queue preset-panel-quality settings tools-quality monitor)

# 缩放档：文件前缀 / Settings.json 的 ui.scale / 截图窗口逻辑尺寸。
SCALE_TAGS=(dpi75 dpi125 dpi200)
SCALE_VALUES=(0.75 1.25 2.0)
SCALE_WINDOWS=(1600x1000 1600x1000 1920x1080)

THEMES=(dark light)

usage() {
  sed -n '2,/^set -euo pipefail/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

# 输出 36 条计划：文件名<TAB>页面 id<TAB>缩放<TAB>主题<TAB>窗口。
matrix_entries() {
  local tag value window theme page name file
  local scale_index page_index
  for scale_index in "${!SCALE_TAGS[@]}"; do
    tag="${SCALE_TAGS[$scale_index]}"
    value="${SCALE_VALUES[$scale_index]}"
    window="${SCALE_WINDOWS[$scale_index]}"
    for theme in "${THEMES[@]}"; do
      for page_index in "${!PAGE_IDS[@]}"; do
        page="${PAGE_IDS[$page_index]}"
        name="${PAGE_NAMES[$page_index]}"
        if [ "$theme" = "dark" ]; then
          file="${tag}-${name}.png"
        else
          file="${tag}-light-${name}.png"
        fi
        printf '%s\t%s\t%s\t%s\t%s\n' "$file" "$page" "$value" "$theme" "$window"
      done
    done
  done
}

resolved_path() {
  if command -v realpath >/dev/null 2>&1 && realpath -m -- "$1" >/dev/null 2>&1; then
    realpath -m -- "$1"
  else
    printf '%s\n' "$1"
  fi
}

write_settings() {
  local data_dir="$1" theme="$2" scale="$3"
  mkdir -p "$data_dir"
  cat >"$data_dir/Settings.json" <<EOF
{
  "ui": {
    "theme": "$theme",
    "scale": $scale
  }
}
EOF
}

png_magic_ok() {
  local file="$1"
  [ "$(head -c 8 "$file" | od -An -tx1 | tr -d ' \n')" = "89504e470d0a1a0a" ]
}

case "${1:-}" in
  --help | -h)
    usage
    exit 0
    ;;
  --dry-run)
    [ "$#" -eq 1 ] || {
      printf '[scale-matrix][错误] --dry-run 不接受其它参数\n' >&2
      exit 2
    }
    matrix_entries
    exit 0
    ;;
esac

if [ "$#" -gt 1 ]; then
  printf '[scale-matrix][错误] 只接受一个输出目录参数（见 --help）\n' >&2
  exit 2
fi

OUT_DIR="${1:-$ROOT/artifacts/screenshot-scale-matrix}"
case "$OUT_DIR" in
  /*) ;;
  *) OUT_DIR="$ROOT/$OUT_DIR" ;;
esac
RESOLVED_OUT="$(resolved_path "$OUT_DIR")"
case "$RESOLVED_OUT" in
  "$ROOT/docs" | "$ROOT/docs/"*)
    printf '[scale-matrix][错误] 拒绝写入公开 docs/ 目录：%s\n' "$RESOLVED_OUT" >&2
    printf '[scale-matrix] 缩放矩阵请输出到 artifacts/ 或临时目录。\n' >&2
    exit 2
    ;;
esac

BACKEND="${FFMPEGFREEUI_RS_BACKEND:-x11}"
PIXEL_SCALE="${WINIT_X11_SCALE_FACTOR:-1.44}"
SHOT_TIMEOUT="${FFMPEGFREEUI_RS_SCREENSHOT_TIMEOUT:-180}"
TIMEOUT_CMD=()
if command -v timeout >/dev/null 2>&1; then
  TIMEOUT_CMD=(timeout "$SHOT_TIMEOUT")
fi

mkdir -p "$OUT_DIR"
LOG_DIR="$OUT_DIR/logs"
DATA_ROOT="$OUT_DIR/.data"
mkdir -p "$LOG_DIR"

printf '[scale-matrix] 输出目录：%s\n' "$OUT_DIR"
printf '[scale-matrix] 后端=%s 像素倍率=%s 单张超时=%ss；共 36 张（3 缩放 × 2 主题 × 6 页面）\n' \
  "$BACKEND" "$PIXEL_SCALE" "$SHOT_TIMEOUT"

printf '[scale-matrix] 构建 app……\n'
./scripts/cargo.sh build -p ffmpegfreeui-rs-app

STARTED="$(date +%s)"
TOTAL=0
OK=0
FAILED=0
while IFS=$'\t' read -r file page scale theme window; do
  [ -n "$file" ] || continue
  TOTAL=$((TOTAL + 1))
  tag="$(printf '%s' "$scale" | tr -d '.')"
  data_dir="$DATA_ROOT/${tag}-${theme}"
  # 每轮重建设置，避免陈旧数据目录/预置队列影响可重复性。
  rm -rf "$data_dir"
  write_settings "$data_dir" "$theme" "$scale"
  out="$OUT_DIR/$file"
  log="$LOG_DIR/$file.log"
  rm -f "$out"
  if "${TIMEOUT_CMD[@]}" env \
    FFMPEGFREEUI_RS_BACKEND="$BACKEND" \
    WINIT_X11_SCALE_FACTOR="$PIXEL_SCALE" \
    FFMPEGFREEUI_RS_DATA_DIR="$data_dir" \
    FFMPEGFREEUI_RS_SCREENSHOT_SIZE="$window" \
    ./scripts/screenshot.sh "$out" --page "$page" >"$log" 2>&1 &&
    [ -s "$out" ] && png_magic_ok "$out"; then
    OK=$((OK + 1))
    printf '[scale-matrix] (%02d/36) %s（页面=%s 缩放=%s 主题=%s 窗口=%s）\n' \
      "$TOTAL" "$file" "$page" "$scale" "$theme" "$window"
  else
    FAILED=$((FAILED + 1))
    printf '[scale-matrix][失败] %s（页面=%s 缩放=%s 主题=%s 窗口=%s）；日志：%s\n' \
      "$file" "$page" "$scale" "$theme" "$window" "$log" >&2
    tail -n 8 "$log" >&2 || true
  fi
done < <(matrix_entries)

ELAPSED="$(($(date +%s) - STARTED))"
printf '[scale-matrix] 完成：成功 %d，失败 %d，合计 %d/36，耗时 %ss\n' \
  "$OK" "$FAILED" "$TOTAL" "$ELAPSED"
if [ "$FAILED" -ne 0 ] || [ "$OK" -ne 36 ]; then
  exit 1
fi
