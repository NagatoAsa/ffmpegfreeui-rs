#!/usr/bin/env bash
# 布局越界自动回归（headless，无需显示器/GPU）。
#
# 覆盖：
# - 矩阵 A（逻辑工作区保持）：15 个参数面板子页 × 5 个窗口尺寸 ×
#   6 个缩放（0.75/1.0/1.25/1.5/1.75/2.0）= 450 次渲染；
# - 矩阵 B（物理窗压缩）：15 个参数面板子页 × 3 个受限窗口
#   （1280×800@1.25、1066×667@1.5、960×540@2.0）= 45 次渲染；
# - 新页面/二级窗口/错误弹窗的 0.75–2.0 与压缩定向覆盖（版本管理、编码队列自恢复、
#   参数总览、查看参数窗口、队列、准备、错误引导模态）；
# - 内容边距/高亮边界审查：参数总览文字右内边距、输出文件设置/混流页统一页内边距、
#   FFmpeg 版本管理表格选中/hover 高亮卡左/右/上下留边与圆角不出界；
# - 探针敏感度/opt-in/表格暂停自检与 36 张缩放截图脚本 dry-run 契约。
# 断言已记录的控件（及 AccessKit 节点）矩形不超出水平视口/屏幕（垂直滚动允许）。
# 失败信息包含：页面 / 窗口尺寸 / 缩放 / 控件标识 / rect / 视口。
#
# 用法：
#   scripts/layout-regression.sh
#   scripts/layout-regression.sh -- --nocapture   # 透传参数（默认已带 --nocapture）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

printf '\n==> 布局越界回归（ffmpegfreeui-rs-ui --lib layout_probe）\n'
printf '    矩阵 A 450 次（15 页×5 窗×6 缩放）+ 矩阵 B 45 次（15 页×3 压缩窗）+ 新页面/弹窗/边距与高亮边界覆盖\n'
started="$(date +%s)"
set +e
./scripts/cargo.sh test -p ffmpegfreeui-rs-ui --lib layout_probe -- --nocapture "$@"
rc=$?
set -e
elapsed="$(($(date +%s) - started))"
if [ "$rc" -eq 0 ]; then
  printf '[layout-regression] 通过（layout_probe 全量；耗时 %ss）\n' "$elapsed"
else
  printf '[layout-regression][失败] layout_probe 未通过（exit=%s；耗时 %ss）\n' "$rc" "$elapsed" >&2
fi
exit "$rc"
