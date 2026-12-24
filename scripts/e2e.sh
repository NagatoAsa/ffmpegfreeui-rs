#!/usr/bin/env bash
# ffmpegfreeui-rs 端到端验收：无窗口自检 + 报告断言。
#
# 用法：
#   scripts/e2e.sh [工作目录]        # 默认 artifacts/self-test
#
# 依赖真实环境：ffmpeg / ffprobe 必须可用（自检要求，不静默跳过）。
# 流程：构建并运行 `ffmpegfreeui-rs --self-test <目录>`（lavfi 素材 → generate_plan → 编码队列 3 任务/并发 2/
#       暂停恢复 → 质量评测 → 比特率分析 → 混流/抽流 → 分段编码/合并），再用 Python 断言报告
#       各段 ok、暂停期间进度冻结、输出文件存在、分段输出帧数/音频/无 .3fui-* 残留。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARTIFACTS="${1:-$ROOT/artifacts/self-test}"
cd "$ROOT"

echo "[e2e] 清理旧自检产物：$ARTIFACTS"
rm -rf "$ARTIFACTS"

echo "[e2e] 运行 ffmpegfreeui-rs --self-test（无窗口，真实 ffmpeg）..."
"$ROOT/scripts/cargo.sh" run -q -p ffmpegfreeui-rs-app -- --self-test "$ARTIFACTS"

REPORT="$ARTIFACTS/self-test-report.json"
if [ ! -f "$REPORT" ]; then
  echo "[e2e][错误] 未生成自检报告：$REPORT" >&2
  exit 1
fi

echo "[e2e] 断言自检报告：$REPORT"
python3 - "$REPORT" <<'PY'
import json
import os
import sys

report_path = sys.argv[1]
with open(report_path, encoding="utf-8") as handle:
    report = json.load(handle)

errors: list[str] = []
if not report.get("ok"):
    errors.append("report.ok 为 false")
sections = report.get("sections", {})
required = [
    "environment",
    "prepare",
    "queue",
    "quality",
    "bitrate",
    "mux",
    "extract",
    "segmented",
]
for name in required:
    section = sections.get(name)
    if section is None:
        errors.append(f"缺少报告段：{name}")
    elif not section.get("ok"):
        errors.append(f"报告段失败：{name}：{section.get('error', '')}")

queue = sections.get("queue", {}).get("details", {})
if not queue.get("pauseProgressFrozen"):
    errors.append("暂停期间进度未冻结（pauseProgressFrozen != true）")
pause = queue.get("pause", {})
if not pause.get("concurrentActivityEvents"):
    errors.append("暂停窗口内没有其它任务活动作为冻结判定的对照")
if queue.get("tasks") != 3:
    errors.append(f"任务数量异常：{queue.get('tasks')}")
if queue.get("maxConcurrent") != 2:
    errors.append(f"并发未达到 2：{queue.get('maxConcurrent')}")
outputs = queue.get("outputs", [])
if len(outputs) != 3:
    errors.append(f"编码输出数量异常：{len(outputs)}")
for output in outputs:
    if not output.get("sizeBytes"):
        errors.append(f"编码输出为空：{output.get('path')}")

metrics = sections.get("quality", {}).get("details", {}).get("metrics", {})
for metric in ("psnr", "ssim"):
    if metric not in metrics:
        errors.append(f"质量评测缺少指标：{metric}")

segmented = sections.get("segmented", {}).get("details", {})
if not segmented:
    errors.append("缺少分段自检详情（segmented.details）")
else:
    expected_frames = segmented.get("expectedFrames")
    if expected_frames != 61:
        errors.append(f"分段自检期望帧数异常：{expected_frames}")
    if segmented.get("frames") != expected_frames:
        errors.append(
            f"分段输出帧数异常：{segmented.get('frames')}（期望 {expected_frames}）"
        )
    if not segmented.get("hasAudio"):
        errors.append("分段输出缺少音频流")
    if not segmented.get("hasVideo"):
        errors.append("分段输出缺少视频流")
    if not segmented.get("checkpointClean"):
        errors.append("分段成功输出后仍残留 .3fui-* 检查点目录")
    if not segmented.get("writingMp4Clean"):
        errors.append("分段成功输出后仍残留 writing.mp4")
    if segmented.get("residualEntries"):
        errors.append(f"分段输出目录存在残留：{segmented.get('residualEntries')}")
    if not segmented.get("logHasCompletion"):
        errors.append("分段任务日志缺少正常完成信息")
    if not segmented.get("videoEncoder"):
        errors.append("分段自检未记录视频编码器")
    if not segmented.get("ffmpegVersion"):
        errors.append("分段自检未记录 FFmpeg 版本")
    source_duration = segmented.get("sourceDurationSecs")
    output_duration = segmented.get("outputDurationSecs")
    if source_duration is None or output_duration is None:
        errors.append("分段自检缺少源/输出时长")
    elif abs(output_duration - source_duration) > 1.0:
        errors.append(
            f"分段输出时长偏离源：输出 {output_duration} / 源 {source_duration}"
        )
    for label, key in (("源", "source"), ("输出", "output")):
        path = segmented.get(key)
        if not path:
            errors.append(f"分段自检缺少{label}路径")
        elif not os.path.isfile(path):
            errors.append(f"分段{label}文件不存在：{path}")
    if segmented.get("outputSizeBytes", 0) <= 0:
        errors.append("分段输出文件为空")

if errors:
    print("[e2e][错误] 自检报告断言失败：", file=sys.stderr)
    for error in errors:
        print(f"  - {error}", file=sys.stderr)
    sys.exit(1)

print(
    "[e2e] 报告断言通过："
    f"{len(required)} 段全绿（含 segmented），3 个编码输出存在，暂停期间进度冻结=true，"
    f"分段输出 {segmented.get('frames')} 帧/音频={segmented.get('hasAudio')}"
)
PY

echo "[e2e] 全部通过；报告：$REPORT"
