#!/usr/bin/env bash
# ffmpegfreeui-rs CLI 独立验收：--help/--version/--screenshot、启动参数、单实例（不含网络功能）。
#
# 用法：
#   scripts/verify-cli.sh [产物目录]     # 默认 artifacts/verification/cli
#
# 依赖：本机可构建 ffmpegfreeui-rs-app、DISPLAY 可用（单实例需要真实窗口进程）、ffprobe 无要求。
# 全部断言通过时退出码 0，并打印 PASS 摘要；失败时打印 FAIL 并返回非 0。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACTS="${1:-$ROOT/artifacts/verification/cli}"
cd "$ROOT"
export DISPLAY="${DISPLAY:-:0}"

BIN="$ROOT/target/debug/ffmpegfreeui-rs"
SAMPLE="${FFMPEGFREEUI_RS_TEST_MEDIA:-$ROOT/test-media/sample.mkv}"
SOCKET="/tmp/ffmpegfreeui-rs-$(id -u).sock"
PASS=0
FAIL=0

note() { printf '[verify-cli] %s\n' "$*"; }
ok() { PASS=$((PASS + 1)); printf '[verify-cli][PASS] %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf '[verify-cli][FAIL] %s\n' "$*" >&2; }
expect_grep() { # expect_grep <文件> <PATTERN> <说明>
  if grep -qE "$2" "$1"; then ok "$3"; else bad "$3（未在 $1 找到：$2）"; fi
}

note "清理产物与 ffmpeg 构建"
rm -rf "$ARTIFACTS"
mkdir -p "$ARTIFACTS"
rm -f "$SOCKET"
"$ROOT/scripts/cargo.sh" build -p ffmpegfreeui-rs-app >"$ARTIFACTS/build.log" 2>&1
[ -x "$BIN" ] || { echo "未找到 ffmpegfreeui-rs 可执行文件：$BIN" >&2; exit 1; }
ok "构建 ffmpegfreeui-rs-app"

# ---------------------------------------------------------------------------
# 1. --help / --version / 未知 --page 回退 / --screenshot
# ---------------------------------------------------------------------------
"$BIN" --help >"$ARTIFACTS/help.txt" 2>&1
expect_grep "$ARTIFACTS/help.txt" '启动参数:' "--help 输出启动参数说明"
expect_grep "$ARTIFACTS/help.txt" '\-i <文件>' "--help 列出 -i 输入参数"
expect_grep "$ARTIFACTS/help.txt" '\-ffmpeg <参数\.\.\.>' "--help 保留 -ffmpeg 独立命令行任务"
expect_grep "$ARTIFACTS/help.txt" 'FFMPEGFREEUI_RS_SOCKET_PATH' "--help 输出单实例环境变量说明"
expect_grep "$ARTIFACTS/help.txt" 'FFmpeg 版本管理' "--help 指向 FFmpeg 版本管理页"
if grep -qE -- '--ffmpeg|--ffprobe|--ffplay' "$ARTIFACTS/help.txt"; then
  bad "--help 仍包含已移除的 CLI 路径覆盖选项"
else
  ok "--help 不再包含已移除的 --ffmpeg/--ffprobe/--ffplay"
fi
if grep -qE 'NO_UDP|UDP 远程调用' "$ARTIFACTS/help.txt"; then
  bad "--help 仍包含已移除的 UDP 选项"
else
  ok "--help 不再包含已移除的 NO_UDP/UDP 远程调用"
fi
"$BIN" --version >"$ARTIFACTS/version.txt" 2>&1
expect_grep "$ARTIFACTS/version.txt" 'ffmpegfreeui-rs [0-9]+\.[0-9]+\.[0-9]+' "--version 输出版本号"

# 已移除的 --ffmpeg/--ffprobe/--ffplay 路径覆盖：不再作为 CLI 选项，也不影响启动/解析。
# 以 @ 开头的路径确保旧实现会把它当作“不存在且不可执行”的覆盖而启动失败；新实现忽略这些未知参数。
"$BIN" --ffmpeg "$ARTIFACTS/@missing-ffmpeg" --ffprobe "$ARTIFACTS/@missing-ffprobe" \
  --ffplay "$ARTIFACTS/@missing-ffplay" --screenshot "$ARTIFACTS/ignored-override.png" \
  --data-dir "$ARTIFACTS/data-ignored-override" >"$ARTIFACTS/ignored-override.log" 2>&1
if [ -s "$ARTIFACTS/ignored-override.png" ]; then
  ok "已移除的 --ffmpeg/--ffprobe/--ffplay 参数被忽略且启动成功"
else
  bad "已移除的 --ffmpeg/--ffprobe/--ffplay 参数不应阻止启动"
fi
if grep -qE '不可执行|CLI 路径覆盖' "$ARTIFACTS/ignored-override.log"; then
  bad "已移除的 CLI 路径覆盖仍产生旧错误/提示"
else
  ok "已移除的 CLI 路径覆盖不产生旧错误/提示"
fi

"$BIN" --screenshot "$ARTIFACTS/smoke.png" --page unsupported-page --data-dir "$ARTIFACTS/data-smoke" \
  >"$ARTIFACTS/screenshot.log" 2>&1
[ -s "$ARTIFACTS/smoke.png" ] && ok "--screenshot 生成 PNG" || bad "--screenshot 未生成 PNG"
expect_grep "$ARTIFACTS/screenshot.log" '未知页面 id' "未知 --page 回退并打印中文警告"

# ---------------------------------------------------------------------------
# 2. 3FUI 启动参数：-i / -3fui_file / 入出点 / -test / -ffmpeg
# ---------------------------------------------------------------------------
"$BIN" --screenshot "$ARTIFACTS/startup-args.png" --data-dir "$ARTIFACTS/data-args" \
  -i "$SAMPLE" -3fui_file 测试预设 \
  -3fuiVideoHelperInPointTime 00:00:05.000 -3fuiVideoHelperOutPointTime 00:00:10.000 \
  -test >"$ARTIFACTS/startup-args.log" 2>&1
expect_grep "$ARTIFACTS/startup-args.log" '预设任务：输入=.*测试预设' "启动参数 -i/-3fui_file 解析"
expect_grep "$ARTIFACTS/startup-args.log" '参数面板剪辑区间.*粗剪' "入出点写入参数面板并强制粗剪"
expect_grep "$ARTIFACTS/startup-args.log" '哔哔' "-test 测试弹窗事件"
[ -s "$ARTIFACTS/startup-args.png" ] && ok "带启动参数截图成功" || bad "带启动参数截图失败"

"$BIN" --screenshot "$ARTIFACTS/startup-ffmpeg.png" --data-dir "$ARTIFACTS/data-ffmpeg" \
  -ffmpeg ffmpeg -i "/tmp/输入 文件.mkv" -c:v libsvtav1 -crf 30 -c:a aac "/tmp/输出 文件.mkv" \
  >"$ARTIFACTS/startup-ffmpeg.log" 2>&1
expect_grep "$ARTIFACTS/startup-ffmpeg.log" '独立命令行任务' "-ffmpeg 独立命令行任务解析"
expect_grep "$ARTIFACTS/startup-ffmpeg.log" '输入 文件.mkv' "-ffmpeg 参数切分/任务名"
[ -s "$ARTIFACTS/startup-ffmpeg.png" ] && ok "独立命令行启动截图成功" || bad "独立命令行启动截图失败"

# ---------------------------------------------------------------------------
# 3. 单实例：首实例常驻 → 第二实例转发 → 首实例收到参数
# ---------------------------------------------------------------------------
note "单实例转发验收（两进程）"
rm -f "$SOCKET"
"$BIN" --data-dir "$ARTIFACTS/data-instance" >"$ARTIFACTS/instance-first.log" 2>&1 &
FIRST_PID=$!
SOCKET_READY=false
for _ in $(seq 1 150); do
  if [ -S "$SOCKET" ]; then SOCKET_READY=true; break; fi
  sleep 0.1
done
if $SOCKET_READY; then ok "首实例创建 Unix socket（$SOCKET）"; else bad "首实例未创建 socket"; fi

"$BIN" -i "$SAMPLE" -3fui_file 转发预设 -3fuiVideoHelperOutPointTime 00:00:09 \
  >"$ARTIFACTS/instance-second.log" 2>&1
SECOND_EXIT=$?
[ "$SECOND_EXIT" -eq 0 ] && ok "第二实例退出码 0（转发后退出）" || bad "第二实例退出码 $SECOND_EXIT"
expect_grep "$ARTIFACTS/instance-second.log" '已向正在运行的实例转发启动参数' "第二实例打印转发提示"
sleep 1
if grep -qE '来源：单实例转发' "$ARTIFACTS/instance-first.log"; then
  ok "首实例收到转发参数"
else
  bad "首实例未收到转发参数"
fi
expect_grep "$ARTIFACTS/instance-first.log" '出点=00:00:09' "转发参数内容完整（出点）"
kill -TERM "$FIRST_PID" 2>/dev/null || true
wait "$FIRST_PID" 2>/dev/null || true
rm -f "$SOCKET"

# ---------------------------------------------------------------------------
# 4. 环境变量禁用开关
# ---------------------------------------------------------------------------
FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE=1 "$BIN" --screenshot "$ARTIFACTS/env-flags.png" \
  --data-dir "$ARTIFACTS/data-env" >"$ARTIFACTS/env-flags.log" 2>&1
[ -s "$ARTIFACTS/env-flags.png" ] && ok "FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE 开关下可启动" || bad "环境变量开关启动失败"

# ---------------------------------------------------------------------------
# 汇总
# ---------------------------------------------------------------------------
printf '\n[verify-cli] 结果：PASS=%d FAIL=%d（产物：%s）\n' "$PASS" "$FAIL" "$ARTIFACTS"
if [ "$FAIL" -ne 0 ]; then
  exit 1
fi
