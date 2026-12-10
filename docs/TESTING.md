# FreeFUI 测试指南

本文说明 FreeFUI 的测试分层、常用命令、截图矩阵与发布前检查。功能状态与已知差异见
[FEATURE-MATRIX.md](FEATURE-MATRIX.md)。

## 1. 快速开始

```bash
scripts/test.sh                 # fmt --check + clippy -D warnings + 全 workspace 测试
scripts/test.sh --quick         # 跳过 clippy（快速跑测试）
scripts/e2e.sh                  # 无窗口端到端自检（需要本机 ffmpeg）
target/release/freefui --self-test artifacts/self-test   # release 二进制内置自检
scripts/screenshot.sh --all artifacts/screenshots        # 40 页截图矩阵（需图形会话）
```

在受限环境（无系统 C 工具链 / `crates.io` 直连不稳定）中，构建与测试统一走 `scripts/cargo.sh …`；
普通开发机也可以直接使用标准 `cargo`。

> **v0.6.9 验收**：Windows 原生 GPU 监控/3FUI 监控页；Windows 实机 `849 passed / 0 failed / 4 ignored`，
> `fmt --check` 通过，监控页 0 控制台闪窗；Linux CI `fmt / clippy / test` 全绿。Linux 采样逻辑未改，
> 详细平台差异见 [FEATURE-MATRIX.md](FEATURE-MATRIX.md)。

## 2. 测试分层

| 层级 | 位置/命令 | 说明 |
| --- | --- | --- |
| 单元测试 | 各 crate `#[cfg(test)] mod tests` | 纯逻辑、解析、命令生成、状态机 |
| 集成测试 | `crates/*/tests/*.rs` | 跨模块链路；黄金快照在 `crates/core/tests/golden/` |
| 真实外部程序 | `FREEFUI_TEST_*` 环境变量门控 | 调用本机 ffmpeg/ffprobe；默认不跑，普通 `cargo test` 不依赖外部程序 |
| 无窗口自检（e2e） | `scripts/e2e.sh` | 命令生成 → 编码队列 → 质量评测 → 比特率 → 混流 → 抽流 全链路 |
| 截图矩阵 | `scripts/screenshot.sh --all` | 40 页深色 + 6 张浅色；用于人工检查中文排版/主题/布局（v0.6.8 起任务日志窗口含多任务 Tab） |
| 发布前检查 | 见 §6 | release 构建 + 二进制冒烟 + 体积/启动时间 + 跨平台编译检查 |

真实外部程序测试的环境变量（示例）：

```bash
FREEFUI_TEST_REAL_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test tools_real
FREEFUI_TEST_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test queue_integration
FREEFUI_TEST_VMAF_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test tools_real
```

测试约定：core 逻辑优先 TDD；命令生成使用黄金快照；真实 ffmpeg 用例必须门控；纯文档改动也应跑
`scripts/test.sh`；测试应能在无网络、无 gcc、`$HOME` 只读的环境下通过。

## 3. 队列持久化 / 恢复 / 断开验收

队列文件位于数据目录（默认可执行文件旁 `data/`，可用 `--data-dir` / `FREEFUI_DATA_DIR` 覆盖）：
`QueueTasks.json`（主文件）+ `QueueTasks.json.bak`（备份）。空队列保存会删除两者。

手动验收步骤：

```bash
# A. 退出恢复：加一个任务并开始 → 关闭窗口确认 → 用同一数据目录重启 → 队列恢复（运行中断开/已停止）
target/release/freefui --data-dir /tmp/freefui-queue-check
cat /tmp/freefui-queue-check/QueueTasks.json

# B. 崩溃恢复：任务运行中 kill -9 主程序 → 同数据目录重启 → 任务显示「断开」；可停止/恢复
# C. 坏文件容错：手工破坏 QueueTasks.json → 启动应归档为 .corrupt-*、可回退 .bak，并在后续保存重建
```

GUI 内退出统一使用 Detach 语义（不杀子进程），重启后由进程身份（PID + starttime + boot_id）校验断开态。

## 4. 截图矩阵

```bash
FREEFUI_BACKEND=x11 ./scripts/screenshot.sh --all docs/screenshots
scripts/screenshot.sh docs/screenshots/page-start.png --page start      # 单页
FREEFUI_SCREENSHOT_SIZE=1184x661 ./scripts/screenshot.sh out.png --page start   # 窄窗
```

浅色主题截图使用独立数据目录（`Settings.json` 写 `{"version":1,"ui":{"theme":"light","scale":1.0}}`）：

```bash
FREEFUI_DATA_DIR=artifacts/light-data scripts/screenshot.sh docs/screenshots/theme-light-start.png --page start
```

页面 id 清单可直接查看：`scripts/screenshot.sh --list`。截图验收要点：中文无方块、深浅主题对比度正常、
布局无溢出、关键状态（运行/暂停/错误/断开）颜色正确。

## 5. 调试与截图钩子（仅自动化/演示用，正常运行不触发）

| 环境变量 | 作用 |
| --- | --- |
| `FREEFUI_DATA_DIR` | 数据目录根（低于 `--data-dir`，高于可执行文件旁默认目录） |
| `FREEFUI_BACKEND=auto\|wayland\|x11` | Linux 窗口后端；X11/XWayland 支持从文件管理器拖拽文件（Wayland 原生后端受限于 winit，暂不支持拖放） |
| `FREEFUI_WINDOW_CHROME=auto\|custom\|system` | 窗口边框策略（默认自绘标题栏） |
| `FREEFUI_SCREENSHOT_SIZE=<W>x<H>` | 截图模式逻辑尺寸（默认 1280×960） |
| `FREEFUI_INTERNAL_PICKER=1` | 强制使用内置文件选择器（无 XDG Portal 的极简桌面） |
| `FREEFUI_PICKER_DEMO=1` | 启动即打开内置文件选择器（`FREEFUI_PICKER_DEMO_DIR` 覆盖起始目录） |
| `FREEFUI_NATIVE_PICKER_DEMO=1` | 启动即打开系统原生文件选择器 |
| `FREEFUI_PREPARE_QUEUE_DEMO=1` | 注入演示媒体并执行一次「加入编码队列」（`FREEFUI_PREPARE_QUEUE_DEMO_DIR` 指定媒体目录） |
| `FREEFUI_DIALOG_DEMO=<kind>` | 启动即打开指定滤镜弹窗（`frame_extract`/`interp`/`fruc`/`superres`/`denoise`/`sharpen`/`grain`/`deband`/`interlace`/`flip`/`burn_subtitles` 等） |
| `FREEFUI_PROBE_FILE=<路径>` | 媒体信息页启动即加载指定文件 |
| `FREEFUI_NO_SINGLE_INSTANCE=1` | 禁用单实例转发（并行截图/测试用） |

## 6. 发布前检查

```bash
# 1) release 构建
scripts/cargo.sh build --release -p freefui-app

# 2) 二进制冒烟（截图模式：打开页面→截图→退出）
DISPLAY=:0 timeout 20 ./target/release/freefui \
  --data-dir /tmp/freefui-release-check --screenshot /tmp/freefui-release.png
test -s /tmp/freefui-release.png

# 3) 体积与启动
ls -lh target/release/freefui
/usr/bin/time -f '启动耗时 %es' env DISPLAY=:0 timeout 20 \
  ./target/release/freefui --data-dir /tmp/freefui-release-check --screenshot /tmp/freefui-release2.png

# 4) 全量回归
scripts/test.sh
scripts/e2e.sh
target/release/freefui --self-test artifacts/self-test

# 5) 截图矩阵（发布版 UI 变化时）
FREEFUI_BACKEND=x11 scripts/screenshot.sh --all docs/screenshots

# 6) 新增能力回归（v0.6.10：Linux 原生 GPU provider / journal / 多任务 Tab / 硬解回退）
cargo test -p freefui-platform gpu::linux
cargo test -p freefui-platform --test linux_gpu_native
# ps 确认性能监控运行期间无 nvidia-smi 子进程
cargo test -p freefui-core queue::
cargo test -p freefui-ui queue_log::
cargo test -p freefui-core tools::quality
cargo test -p freefui-app tool_host

# 7) 跨平台编译检查（CI 的 cross-check job 自动执行；本机需先 rustup target add）
cargo check --workspace --target x86_64-pc-windows-msvc
cargo check --workspace --target aarch64-pc-windows-msvc
cargo check --workspace --target aarch64-unknown-linux-gnu
```

## 7. 已知验收边界

- **Linux** 为主要验证平台（x86_64/arm64）；**Windows** x64/arm64 已支持构建与基础运行（Job Object 进程树终止、
  ntdll 暂停/恢复、后台控制台隐藏、explorer 定位；单实例暂未实现，允许多开）；**macOS** 为实验性支持且构建未签名。
- ARM64 产物由 CI 交叉构建，未在 ARM64 实机跑 GUI 冒烟（本地/CI 仅做 `cargo check` + 原生 x86_64 冒烟）。
- 文件选择器默认走系统原生对话框；无 XDG Desktop Portal 时可用内置选择器降级。
- Wayland 原生后端受 winit 拖放实现限制，暂不支持从文件管理器拖拽文件；可用 X11/XWayland 或「浏览文件/粘贴路径」。
- GPU 监控为系统级尽力而为：Windows 走 DXGI+PDH+NVML；Linux 走原生 provider
  （NVIDIA NVML `.so`、AMD `sysfs`、Intel i915/xe fdinfo+rc6），产品路径不再 spawn `nvidia-smi`；
  无 GPU/权限时降级。NVIDIA 无逐引擎、AMD 仅 3D、Intel 逐引擎依赖内核 fdinfo；未做进程级归属。
- VMAF 分数依赖本机 FFmpeg 构建与模型文件；v0.6.6 起对齐方式为等比缩放+补黑、取段为精准 seek，
  与旧版本成绩不可直接比较；v0.6.8 起质量评测默认硬解优先，失败自动回退软件解码（CUDA 路径待实机验证）。
- 队列持久化 v0.6.8 起为「检查点 + 增量 journal」；旧版全量 JSON 会在下次保存时自动重建，无需手工迁移。
- 任务日志窗口 v0.6.8 起为单窗多任务 Tab；每任务独立多 viewport 尚未实现。
- 导航/勾选/开关过渡与浮层/模态入场动画受设置「动画」开关控制；`--screenshot` 截图模式强制关闭动画。
- 播放器使用外部 `ffplay`/`mpv`，不嵌入窗口。
