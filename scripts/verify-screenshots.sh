#!/usr/bin/env bash
# ffmpegfreeui-rs 全页面截图矩阵：遍历主页面/子页面路由 id 生成截图。
#
# 用法：
#   scripts/verify-screenshots.sh [产物目录]    # 默认 artifacts/verification/screenshots
#
# 需要 DISPLAY 可用（默认 :0）。每个页面单独启动一次应用（截图模式自动退出），
# 产物：<目录>/<路由id>.png + index.txt（逐页结果/大小/退出码）+ 汇总。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:-$ROOT/artifacts/verification/screenshots}"
cd "$ROOT"
export DISPLAY="${DISPLAY:-:0}"
SAMPLE="$ROOT/test-media/sample.mkv"

# 路由 id 清单（与 ui/src/state.rs 的 Page/ParamPage/SettingsPage/ToolsPage 对齐）。
PAGES=(
  start
  queue
  prepare
  prepare-demo
  preset-panel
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
  widgets-demo-overlay
)

rm -rf "$OUT"
mkdir -p "$OUT"
INDEX="$OUT/index.txt"
: >"$INDEX"
PASS=0
FAIL=0
TOTAL_START=$(date +%s)
note() { printf '[verify-shots] %s\n' "$*"; }

note "构建 ffmpegfreeui-rs-app"
"$ROOT/scripts/cargo.sh" build -p ffmpegfreeui-rs-app >"$OUT/build.log" 2>&1 ||
  { note "构建失败，见 $OUT/build.log"; exit 1; }

for id in "${PAGES[@]}"; do
  file_name="${id//\//_}.png"
  output="$OUT/$file_name"
  log="$OUT/${id//\//_}.log"
  args=(--screenshot "$output" --page "$id" --data-dir "$OUT/data")
  env_prefix=()
  if [ "$id" = "probe" ] && [ -f "$SAMPLE" ]; then
    env_prefix=(env "FFMPEGFREEUI_RS_PROBE_FILE=$SAMPLE")
  fi
  "${env_prefix[@]}" "$ROOT/target/debug/ffmpegfreeui-rs" "${args[@]}" >"$log" 2>&1
  exit_code=$?
  if [ -s "$output" ]; then
    size=$(stat -c '%s' "$output")
    printf '%-8s %-28s %-8s %s\n' "PASS" "$id" "$size" "$exit_code" >>"$INDEX"
    PASS=$((PASS + 1))
  else
    printf '%-8s %-28s %-8s %s\n' "FAIL" "$id" "-" "$exit_code" >>"$INDEX"
    FAIL=$((FAIL + 1))
  fi
done

TOTAL_END=$(date +%s)
SUM=$((TOTAL_END - TOTAL_START))
note "截图完成：PASS=$PASS FAIL=$FAIL 总耗时=${SUM}s（产物：$OUT）"
cat "$INDEX"
cat >>"$INDEX" <<EOF

汇总：PASS=$PASS FAIL=$FAIL 总耗时=${SUM}s
EOF
[ "$FAIL" -eq 0 ]
