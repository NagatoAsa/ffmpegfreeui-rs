#!/usr/bin/env bash
# B1 布局越界自动回归（headless，无需显示器/GPU）。
#
# 渲染 15 个参数面板子页（含预设管理）× 窗口尺寸矩阵 × 缩放 1.0/1.25，
# 断言已记录的参数控件矩形不超出水平视口（垂直滚动允许）。
# 失败信息包含：页面 / 窗口尺寸 / 缩放 / 控件标识 / rect / 视口。
#
# 用法：
#   scripts/layout-regression.sh
#   scripts/layout-regression.sh -- --nocapture   # 透传参数（默认已带 --nocapture）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

printf '\n==> 布局越界回归（ffmpegfreeui-rs-ui --lib layout_probe）\n'
./scripts/cargo.sh test -p ffmpegfreeui-rs-ui --lib layout_probe -- --nocapture "$@"
