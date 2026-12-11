# FreeFUI — 跨平台 FFmpeg 图形界面

FreeFUI 是一款开源桌面应用：用 **Rust + egui** 重新实现 FFmpegFreeUI（3FUI）的 FFmpeg 图形界面，
界面语言为**简体中文**，目标平台为 **Linux / Windows / macOS**。它把「加文件 → 调参数 → 存/取预设 → 加入队列 → 编码/监控」串成完整工作流，
并内置预设、编码器数据库、队列管理、集成工具、媒体信息、性能监控与主题系统。

**Linux** 是当前主要开发与实机验证平台；**Windows** 是一等支持目标（构建、平台集成、发布与问题修复优先）；
**macOS** 为实验性支持、构建未签名。功能与验证差异见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)。

> **项目性质**：FreeFUI 是 FFmpegFreeUI（3FUI）的**跨平台重实现**，由第三方开发者维护，**非原作者、非官方项目**。
> 原项目仅面向 Windows + .NET WinForms，本项目因其跨平台支持不足，参考原项目公开源码与界面/交互行为，
> 用 Rust + egui 独立重写：**不直接使用原项目代码，也不使用原项目的 UI 架构（LakeUI）**。
> 项目自身代码以 **MIT** 许可发布（Copyright (c) 2026 NagatoAsa）；参考项目 FFmpegFreeUI 同为
> **MIT** 许可（Copyright (c) 1059 Studio）。运行时调用用户自行安装的 FFmpeg，不捆绑、不链接、不修改 FFmpeg。
> 第三方依赖、参考项目与字体许可见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

[![CI](https://github.com/NagatoAsa/ffmpegfreeui-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/NagatoAsa/ffmpegfreeui-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/NagatoAsa/ffmpegfreeui-rs)](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**当前版本：v0.7.2**

## 功能特性

| 模块 | 能力 |
| --- | --- |
| 核心转码 | 阶段化命令生成（普通 / 取时长 / 二压两遍）、九桶顺序、三层参数转义、自动命名与冲突检测、`argv` 直接执行 |
| 参数面板 | 15 个子页：总览、预设管理、输出、解码、视频编码器、画面帧、质量、色彩管理、音频、剪辑区间、滤镜排序、自定义参数、流控制、附加内容、视频帧服务器；13 个滤镜弹窗；视频编码器页含**基准测试**（testsrc2 合成源、10 秒窗口、FPS 评价与资源采样） |
| 预设系统 | 188 字段 / 26 枚举的预设模型，JSON 导入导出、校验与规范化迁移、原子存储、内置预设；**保存新预设/覆盖当前拆分**（重名自动避让、绝不覆盖）、用户预设拖拽排序、默认来源「用户自定义」 |
| 编码器数据库 | 视频/图片 **74 项**、音频 **39 项**、分类 30 个；容器能力表、自定义编码器、质量参数与像素格式支持信息 |
| 编码队列 | 状态机、并发、暂停/恢复/停止、进度与日志（进度日志独立上限/「进度日志」模式/单行截断）；`QueueTasks.json` **主/备双写**持久化（损坏归档/NUL 容错/重复 ID 校验）、启动静默恢复、断开态身份校验、公平调度、退出 Detach；多任务批量定位、复制命令行；失败引导与今日/本月免打扰；**任务日志默认虚拟化渲染**（只布局可见行），可切换「选择文本」跨行复制 |
| 集成工具 | 合并、混流、抽流、质量评测（VMAF：运行时模型验证、AUTO 自动选型、等比对齐+补黑、失败隔离、精准取段）、比特率分析、Whisper 字幕命令生成；二级导航 6 个工具页 + 2 个分隔（无占位项） |
| 媒体页面 | ffprobe 媒体信息（结构化 + 原始文本）、外部播放器、性能监控（**Windows：DXGI+PDH+NVML 原生；Linux：NVML `.so` / amdgpu sysfs / i915+xe fdinfo+rc6 原生，无子进程**）；Intel Linux 按「视频编解码（VCS 共用）+ 视频增强（VEBOX）」口径显示 |
| 软件设置 | 界面显示、性能调度、功能设定、高级 **4 个页面**（关于页只保留在主导航）；字体即时应用、自定义编码器、数据目录 |
| 主题与视觉 | **跟随系统 / 浅色模式 / 深色模式**三项（默认深色），深色纯色背景/浅色保留背景图，Palette 集中色槽，DPI/界面缩放，内置字体 HarmonyOS Sans SC |
| 媒体流选择器 | 可视化视频/音频/字幕流勾选，回写流映射参数；详见下方「已知限制」 |
| 外壳与交互 | 自绘标题栏、侧栏导航（搜索/高亮；v0.6.0 二级导航贴边布局）、页面路由、通知（含「不再提示」持久化）、模态、错误引导（今日/本月/永久免打扰）、截图模式、单实例转发；**二级窗口统一样式与淡入/滑入入场**（任务日志/参数/滤镜弹窗/教程/质量图表等） |
| 起始页 / 关于 | 起始页含文档资源、版本与 ffmpeg、变更日志；关于页含版本/MIT/第三方依赖/字体/外部 FFmpeg/快捷键/数据目录 |
| 命令行/自检 | `--data-dir`、`--screenshot`、`--page`、`--preset-file`、`--in-point`、`--out-point`、`--self-test`、`--version` 等；无窗口自检与端到端脚本 |

## 截图

界面截图位于 [`docs/screenshots/`](docs/screenshots/)：**40 页深色矩阵** + **6 张浅色主题截图**（设置页 5→4 页，并清理失效的 `settings/about` 重复截图路由）。
以下为部分页面：

| 起始页面 | 编码队列 |
| --- | --- |
| ![起始页面](docs/screenshots/page-start.png) | ![编码队列](docs/screenshots/page-queue.png) |
| **准备文件** | **参数面板 · 参数总览** |
| ![准备文件](docs/screenshots/page-prepare.png) | ![参数总览](docs/screenshots/param-overview.png) |
| **ffprobe 媒体信息** | **性能监控** |
| ![媒体信息](docs/screenshots/page-probe.png) | ![性能监控](docs/screenshots/page-monitor.png) |
| **集成工具** | **软件设置** |
| ![集成工具](docs/screenshots/page-tools.png) | ![软件设置](docs/screenshots/settings-interface.png) |
| **媒体流选择器** | **浅色主题 · 起始页** |
| ![媒体流选择器](docs/screenshots/param-stream-selector.png) | ![浅色起始页](docs/screenshots/theme-light-start.png) |

浅色主题截图：`theme-light-{start,queue,param-quality,settings,tools-quality,monitor}.png`。

## 构建

要求：Rust stable（edition 2021）与系统 C 工具链（`cc`；Windows 使用 MSVC 构建工具）。普通开发机：

```bash
cargo build --release -p freefui-app     # 产物：target/release/freefui
cargo test --workspace
```

在无 gcc、`$HOME` 只读或 `crates.io` 直连不稳定的最小环境中，可用项目内构建脚本：

```bash
scripts/dev-env/bootstrap.sh                  # 一次性准备（幂等）
scripts/cargo.sh build --release -p freefui-app
```

> 普通 Linux/Windows 开发机优先使用标准 Rust 工具链；`scripts/cargo.sh` 用于本机受限环境。
> 构建缓存写入项目内（`.buildenv/`、`target/`，不提交 git）。
>
> 构建脚本（`scripts/*.sh`）以类 Unix shell 为前提；Windows 原生环境请使用等价的 `cargo` 命令，
> 或使用 CI/交叉编译（测试与验收细节见 [docs/TESTING.md](docs/TESTING.md)）。

## 运行

```bash
./target/release/freefui                     # 启动图形界面
./target/release/freefui --data-dir ./data   # 指定数据目录
./target/release/freefui --page queue        # 直接打开指定页面
./target/release/freefui --self-test         # 无窗口自检（诊断）
./target/release/freefui --version
```

### 外部 FFmpeg 要求

FreeFUI **不随包分发 FFmpeg**，运行前需自行安装 `ffmpeg`、`ffprobe`（预览另需 `ffplay` 或 `mpv`）。
程序会在设置 → 程序目录、`PATH` 与常见路径中查找；也可在设置中显式指定。FFmpeg 的许可证取决于
用户实际安装的构建（可能为 LGPL 或 GPL），请自行确认使用场景符合其许可。

### 数据目录

默认使用平台数据目录（Linux 为 `~/.local/share/freefui` 或 `$XDG_DATA_HOME/freefui`）；可用
`--data-dir` 或 `FREEFUI_DATA_DIR` 覆盖。数据目录包含 `Settings.json`、`QueueTasks.json`、预设目录、
日志缓存等，可整体迁移。

### 环境变量（诊断/自动化）

| 变量 | 作用 |
| --- | --- |
| `FREEFUI_DATA_DIR` | 覆盖数据目录 |
| `FREEFUI_BACKEND=auto\|wayland\|x11` | Linux 窗口后端选择（重启生效） |
| `FREEFUI_WINDOW_CHROME=auto\|custom\|system` | 窗口边框模式（重启生效） |
| `FREEFUI_SCREENSHOT_SIZE=<W>x<H>` | 截图模式逻辑尺寸（默认 1280×960） |
| `FREEFUI_INTERNAL_PICKER=1` | 强制使用内置文件选择器 |
| `FREEFUI_NO_SINGLE_INSTANCE=1` | 禁用单实例转发（并行截图/测试用） |

## 反馈、贡献与安全

- **Bug / 功能建议**：使用 [Issue 模板](https://github.com/NagatoAsa/ffmpegfreeui-rs/issues/new/choose)；
- **使用问题 / 参数交流**：[Discussions](https://github.com/NagatoAsa/ffmpegfreeui-rs/discussions)；
- **安全漏洞**：请勿公开披露，按 [SECURITY.md](SECURITY.md) 私密报告；
- **参与开发**：[CONTRIBUTING.md](CONTRIBUTING.md)；维护者流程见 [docs/MAINTAINING.md](docs/MAINTAINING.md)；
- **社区行为准则**：[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。

## 测试与验收

```bash
scripts/test.sh              # fmt --check + clippy -D warnings + 全 workspace 测试
scripts/test.sh --quick      # 跳过 clippy
scripts/e2e.sh               # 无窗口端到端自检（真实 ffmpeg）
scripts/screenshot.sh --all  # 40 页截图矩阵（输出到 artifacts/screenshots/）
```

**v0.6.9 验收基线**：Linux CI `fmt / clippy / test` 全绿；Windows 实机 `849 passed / 0 failed / 4 ignored`；
Windows 发布资产 `freefui-0.6.9-windows-x86_64.zip` 可运行（`FreeFUI 0.6.9`，SHA256 见 Release 同名 `.sha256`）；
监控页 0 控制台闪窗；截图矩阵沿用 v0.6.8（v0.6.9 仅 Windows GPU 监控页布局变化，Linux 采样逻辑未改）。

**v0.6.12 验收基线**：`test --workspace` **1073 passed / 0 failed / 6 ignored**；fmt/clippy 0；
e2e 7 段全绿；release 二进制 **44,197,752 字节（≈42.15 MiB）**（`FreeFUI 0.6.12`），`--self-test` **7.5s**；
40 页深色 + 6 张浅色截图已重拍。

**v0.7.0 验收基线**：`test --workspace` **1139 passed / 0 failed / 6 ignored**；fmt/clippy 0；
e2e 7 段全绿；release 二进制 **44,439,800 字节（≈42.38 MiB）**（`FreeFUI 0.7.0`），`--self-test` **7.5s**；
40 页深色 + 6 张浅色截图已用中性数据目录（`/usr/bin/ffmpeg`）重拍。

**v0.7.1 验收基线**：`test --workspace` **1175 passed / 0 failed / 6 ignored**；fmt/clippy 0；
e2e 7 段全绿；release 二进制 **44,529,312 字节（≈42.47 MiB）**（`FreeFUI 0.7.1`），`--self-test` **7.5s**；
40 页深色 + 6 张浅色 + **13 张滤镜弹窗**截图已用中性数据目录重拍。

**v0.7.2 验收基线**：`test --workspace` **1175 passed / 0 failed / 6 ignored**；fmt/clippy 0；
e2e 7 段全绿；release 二进制 **44,530,192 字节（≈42.47 MiB）**（`FreeFUI 0.7.2`），`--self-test` **7.6s**；
截图矩阵同 v0.7.1（修复「查看参数」标题栏覆盖）。

完整说明（测试分层、截图矩阵清单、报告字段、环境变量）见 [docs/TESTING.md](docs/TESTING.md)；
逐功能状态与已知差异见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)。

## 发布（GitHub Actions）

推送与 `Cargo.toml` 版本一致的 tag（`v*`）即触发 [Release workflow](.github/workflows/release.yml)：
校验 tag/版本 → 构建 **6 个平台产物**（Linux x86_64/arm64、Windows x86_64/arm64、macOS arm64/x86_64）→
打包（`.tar.gz`/`.zip` 并附 `.sha256` 校验）→ 创建 GitHub Release。

```bash
git tag v0.7.2
git push origin v0.7.2
```

日常 push / PR 会运行 [CI workflow](.github/workflows/ci.yml)（Linux fmt/clippy/test + Windows/Linux ARM64
交叉 `cargo check`）。
发布产物不包含 FFmpeg；macOS 构建未签名，首次运行如被 Gatekeeper 拦截：
`xattr -dr com.apple.quarantine freefui`。

## 已知限制

- **运行时依赖外部 FFmpeg**：不捆绑 FFmpeg，需用户自备；版本/组件差异会影响可用编码器与滤镜。
- **平台支持**：目标平台为 **Linux**（x86_64 / arm64）、**Windows**（x86_64 / arm64）、**macOS**（arm64 / x86_64，实验性、构建未签名）。
  **Linux**（X11/Wayland）是当前主要开发与实机验证平台；**Windows** 是一等支持目标（构建、平台集成、发布与问题修复优先），
  已实现 Job Object 进程树终止、ntdll 暂停/恢复、后台子进程隐藏控制台与资源管理器定位；单实例暂未实现（允许多开）。
  功能与验证差异见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)。
- **文件选择器**：默认调用系统原生对话框（Linux 需 XDG Desktop Portal）；极简桌面可用内置选择器降级
  （`FREEFUI_INTERNAL_PICKER=1`）。
- **Wayland 原生后端不支持从文件管理器拖拽文件**：请用「浏览文件/文件夹」「粘贴路径」，或切换 X11/XWayland。
- **播放器不嵌入**：以外部 `ffplay`/`mpv` 进程预览，不提供窗口内嵌播放。
- **GPU 监控为尽力而为（Linux 原生 provider）**：NVIDIA 走 NVML `.so`（利用率/显存/温度/功耗），
  AMD 走 `amdgpu` sysfs（busy/VRAM/hwmon），Intel 走 i915/xe fdinfo + rc6（利用率、共享/专用显存、hwmon）；
  产品路径不再 spawn `nvidia-smi`/`taskkill`。无 GPU/驱动/权限时显示「不可用」并降级。
  本机仅实机验证 Intel（Meteor Lake-P），NVIDIA/AMD 路径为注入 sysfs/NVML 夹具验证；NVIDIA 无逐引擎数据，
  AMD 逐引擎仅 3D，Intel 逐引擎依赖内核 fdinfo `drm-engine-*`；macOS 原生 GPU 仍待实现。
- **Whisper 字幕**：需要本机 FFmpeg 构建含 `whisper` 滤镜，缺失时会明确提示。
- **AV1 进度**：部分 AV1 软件编码器在 flush 前不报告时间，进度可能保持 0%（效率/大小/码率仍刷新）。
- **编码器基准测试**：Linux 资源采样与真实 ffmpeg 命令已验证；Windows 逐进程 GPU（PDH）仅交叉编译与
  单测覆盖，**未经 Windows 实机验证**；无首帧时 15 秒超时保护，极慢的硬件编码器可能被提前终止。
- **任务日志选择模式**：默认虚拟化渲染不受影响；超大日志（数万行）首次进入「选择文本」有一次性的
  整块布局成本（debug 约 1.2s，release 更快），冻结后的滚动/追加不再重排。
- **日志导出**：任务日志窗口支持复制/清空，暂不导出为独立文件。
- **媒体流选择器**：键盘勾选/导航与整行选中态尚未实现；真实多轨样本验证有限。
- **视觉/DPI 边界**：150% 缩放下队列表格使用压缩列而非横向滚动；高 DPI/窄窗的文字换行与像素尺寸
  与像素级设计稿存在正常差异。
- **平台 P2 待办**：部分审计 P2 项尚未完成（后续版本计划跟踪）。

## 目录结构

```
crates/
  core/        # 预设/命令生成/队列/工具逻辑/媒体解析
  platform/    # ffmpeg 定位、子进程、/proc 监控、清理
  ui/          # egui 界面：外壳/主题/控件/页面/截图
  app/         # 入口/配置/事件总线/启动参数/单实例
assets/        # 字体等随包资源
docs/          # 用户文档、测试指南、功能矩阵、截图
scripts/       # 构建/测试/截图/开发环境脚本
```

## 许可

本项目代码以 **MIT** 许可发布，见 [LICENSE](LICENSE)。第三方依赖、字体与外部程序许可说明见
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

## 变更记录

- **v0.7.2**（2026-12-12，修复「查看任务参数」标题栏覆盖）：
  - 修复查看参数窗双栏重复间距把固定 742 宽窗口撑宽约 8px、标题栏右侧露出一条窗口底色的问题；
    移除多余的列间距，新增窗口宽度回归断言（防止再次被内容撑宽）。
  - 验证：`test --workspace` **1175 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、
    release **44,530,192 字节**（`FreeFUI 0.7.2`）、self-test 7.6s。
- **v0.7.1**（2026-12-12，日志视图 / 二级窗口样式 / 布局回归工具）：
  - 任务日志新增「选择文本」与默认虚拟化视图：默认只渲染可见行、长行横向滚动；选择模式可跨行
    选择并 Ctrl+C 复制，进入时冻结快照，追加日志不丢选区；退出后刷新到最新。
  - 任务日志/查看参数/13 个滤镜弹窗/教程/质量评测图表/基准测试确认等二级窗口统一圆角、阴影、
    标题栏与淡入滑入入场动效（尊重动画开关）。
  - 新增布局越界自动回归探针：15 个参数页 × 5 窗口 × 缩放矩阵的 headless 断言，提前拦截窄窗控件溢出。
  - 修复选择模式滚动条宽度抖动导致的整块重排（50k 行冻结帧从秒级降到 ~10ms 级）。
  - 依赖升级 `serde_json` 1.0.157、`regex` 1.13.2。
  - 验证：`test --workspace` **1175 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、
    release **44,529,312 字节**（`FreeFUI 0.7.1`）、self-test 7.5s。
- **v0.7.0**（2026-12-11，对齐上游 6.6.8：基准测试 / 预设保存 / 音频色彩 / UI）：
  - 新增视频编码器基准测试：testsrc2 合成源、10 秒窗口、平均/最低/最高 FPS 与八档评价、
    CPU/RAM/GPU 资源采样；Windows 逐进程 GPU 走 PDH（仅交叉编译与单测，运行时未实机验证）。
  - 预设管理拆分「保存新预设 / 覆盖当前」：重名 `-2/-3…` 自动避让、排他原子写**绝不覆盖**；
    覆盖仅用户预设且二次确认；默认来源改「用户自定义」；用户预设支持拖拽排序（`.preset-order.txt`）。
  - 音频质量与比特率双向互斥（加载旧预设**不静默清值**）；色彩参数按滤镜可用性禁用并说明原因
    （只禁用、不清空已保存值）；GIF 新增 `-loop` 图片质量参数，libaom 描述更新。
  - 质量/音频/输出/画面帧页常驻短标签与中性 tooltip；`ⓘ` 信息图标改为 painter 绘制（不依赖字体码位）；
    媒体信息页改为单滚动区域；修复预设管理行在窄窗口下按钮被挤出、音频质量行裁切等问题。
  - 验证：`test --workspace` **1139 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、
    release **44,439,800 字节**（`FreeFUI 0.7.0`）、self-test 7.5s。
- **v0.6.12**（2026-12-10，路径热重载与监控口径修复）：
  - 修复设置页运行中修改 ffmpeg 路径后，新任务仍启动旧二进制（界面/日志显示新路径）的问题：
    引擎重载设置时同步 `PlanProvider` 的计划路径，`CorePlanProvider` 用 `RwLock` 热更新 ffmpeg/ffprobe。
  - 错误提示区分「缺少解码器」与「硬件初始化失败」，不再把 `av1_qsv` 等编码器名误判为 GPU 驱动问题；
    启动日志打印实际 ffmpeg/ffprobe，任务失败时把最近 40 行日志写入 stderr（journald 可查）。
  - 性能监控修正 Intel Linux 引擎口径：i915/xe 的 VCS 为解码+编码共用、VEBOX 为视频增强，不再把
    「视频编码」误显示为 0%；监控页显示「视频编解码」+「视频增强」并补充口径说明。
  - 验证：`test --workspace` **1073 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、
    release **44,197,752 字节**（`FreeFUI 0.6.12`）、self-test 7.5s。
- **v0.6.11**（2026-12-10，修复体验/身份信息）：
  - 修复错误提示浮层持续闪烁（入场动画不再每帧重置 start；仅首次出现淡入）。
  - 参数总览左右两栏改为**全高**布局、各自滚动，不再只显示一小块；`max_height(460)` 旧限制移除。
  - 硬件编码/解码失败时错误提示补充驱动、`/dev/dri` 权限与软件编码器建议。
  - 关于页补充开发者 `NagatoAsa`、项目主页；Cargo 作者/License 版权改为 `NagatoAsa`。
- **v0.6.10**（2026-12-10，Linux 原生 GPU provider）：NVML `.so`（NVIDIA）、amdgpu sysfs（AMD）、
  i915/xe fdinfo+rc6（Intel）统一到 `GpuSampler`/`GpuReading`，删除 Linux 产品路径 `nvidia-smi`；
  监控页复用 3FUI 布局；Linux `1067 passed / 0 failed / 6 ignored`，e2e 7 段、self-test 7.3s、release 44,199,552 B。
- **v0.6.9**（2026-12-09，Windows 原生 GPU 监控 + 3FUI 监控页）：
  - **Windows GPU 原生遥测**：DXGI + PDH + NVML，三厂适配器/逐引擎占用；不再每秒启动 `nvidia-smi`；
    虚拟显示器重复适配器自动去重。
  - **监控页 3FUI 版式**：内容宽 ≥900 时 40/60 两栏；GPU 区 4 张环形表盘（视频解码/视频编码/显存/功耗）
    + 3 列状态卡（总占用/温度/引擎 3D/Copy/VideoDecode/VideoEncode/Compute）。
  - **外部命令清理**：进程树终止改原生 Toolhelp+TerminateProcess（移除 `taskkill`）；打开文件/目录改
    `ShellExecuteW`（移除 `explorer`/`xdg-open` 的 Windows 分支）；提示音 `PlaySoundW`；质量评测命令补
    `CREATE_NO_WINDOW`。
  - **验证**：Windows `849 passed / 0 failed / 4 ignored`、fmt 通过、监控页 0 控制台闪窗；Linux CI
    fmt/clippy/test 全绿；未改 Linux 采样逻辑。
- **v0.6.8**（2026-12-05，持久化/日志/质量评测/UI 打磨）：
  - **R8 队列 journal v2**：持久化从全量快照双写升级为「检查点 + 增量 journal」（自有格式标识与英文 schema），
    仅追加变化任务；增量 ≥ max(4 MiB, 检查点) 时压缩；保留旧全量 JSON 兼容、主/备择新、尾截断忽略、
    `.corrupt-*` 归档与既有可靠性语义，显著降低持续写盘。
  - **R9 单窗多任务 Tab**：任务日志窗口支持多任务 Tab（打开/切换/关闭、每 Tab 独立缓存/显示模式/滚动），
    适配层支持同时请求/缓存多个任务日志；多 viewport 仍留待后续。
  - **R10 质量评测硬解回退**：普通指标输入侧 `-hwaccel auto`，失败自动 `-hwaccel none` 重试；CUDA VMAF
    失败自动回退软件 `libvmaf`；修正 libvmaf_cuda 输入像素格式 `yuv444p16le`。
  - **LakeUI S1–S3 UI 打磨**：导航/勾选/开关过渡动效（跟随主题动画开关）、浮层/模态入场淡入、
    spinner 改为 33ms 重绘节流；截图模式自动关闭动画保证首帧稳定。
  - **验证**：test **1038 passed / 0 failed / 6 ignored**；fmt/clippy 0；e2e 7 段全绿；release
    **44,125,408 字节（≈42.1 MiB）**（`FreeFUI 0.6.8`）、self-test **7.5s**；40 页深色 + 6 张浅色已重拍。
- **v0.6.7**（2026-12-04，Windows 支持 + 跨平台发布）：
  - **Windows 平台支持**：进程控制改为跨平台实现——Windows 用 **Job Object**（`KILL_ON_JOB_CLOSE`）终止整棵
    进程树、ntdll `NtSuspendProcess/NtResumeProcess` 暂停/恢复、后台子进程 `CREATE_NO_WINDOW` 隐藏控制台；
    资源管理器「定位」使用 `explorer`；单实例功能在 Windows 降级为允许多开；UI/平台层现可在 Windows 编译运行。
  - **发布矩阵**：GitHub Actions 新增 **Linux ARM64**、**Windows ARM64** 产物（共 6 个平台）；CI 增加
    Windows x64/ARM64 与 Linux ARM64 的交叉 `cargo check` 门禁；`actions/checkout` 升级 v6 以支持 SHA-256 仓库。
  - **验证**：`test --workspace` **1004 passed / 0 failed / 6 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,891,608 字节（≈41.9 MiB）**（`FreeFUI 0.6.7`），release `--self-test` **7.5s** 全通过；
    40 页深色矩阵 + 6 张浅色截图已按 v0.6.7 重拍。
- **v0.6.6**（2026-12-04，跟进上游 FFmpegFreeUI 6.6.6）：
  - **VMAF 质量评测（R1–R4）**：尺寸对齐重写——按参考宽等比缩放 + 居中对称补黑到同一画布（奇数边/4:4:4 回退），
    不再按模型分辨率缩放；失败隔离——非 HDR 源显示「非HDR」、AUTO/模型准备失败只废 VMAF 项，PSNR/SSIM/XPSNR
    继续；精准取段——输入侧 `-ss` + `-copyts -start_at_zero` + `trim=start_pts`（微秒精度），长视频晚起点不再
    从头解码；AUTO 4K 阈值改为 `max>2560 || min>1440`。**VMAF 分数/帧数会因此变化，旧成绩不自动重算**。
  - **编码器库/内置预设同步（R5）**：视频 71→74、音频 35→39、分类 28→30；修正 NVENC/SVT-AV1/AMF/QSV/AAC
    参数，补 dnxhd/mpeg2video/qoi 等；内置预设 x264 拆为「8bit 兼容」与「10bit」两个；旧预设未知值可正常加载/导出。
  - **队列日志边界（R7）**：进度日志独立上限（0/100/200/300，默认关闭；非进度日志永不裁剪）、新增「进度日志」
    显示模式、单行截断（普通 16 KiB / 进度 256 字符，UTF-8 安全）。
  - **错误引导与免打扰（R6）**：队列任务失败 / ffmpeg 缺失弹跨平台引导（查看日志、去「功能设定」设置路径），
    支持今日/本月/永久免打扰，与既有「不再提示」共存；同类提示去重、不阻塞队列。
  - **范围说明**：R8 journal v2、R9 每任务窗口、R10 硬解回退**后置未做**；LakeUI 更新按用户指示暂不跟进。
  - **验证**：`test --workspace` **1004 passed / 0 failed / 6 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,892,208 字节（≈41.9 MiB）**（`FreeFUI 0.6.6`），release `--self-test` **7.6s** 全通过；
    40 页深色矩阵 + 6 张浅色截图已按 v0.6.6 重拍。
- **v0.6.5**（2026-11-24，跟进上游 FFmpegFreeUI 6.6.0）：
  - **队列持久化加固 v2**：`QueueTasks.json` 主文件 + `.bak` 双写（均 fsync）；加载先主后备、容错 JSON 边界
    NUL/空白/BOM；坏文件归档 `.corrupt-*`（保留原始数据）后继续可写；校验版本/任务/重复 TaskId；保存异常不崩溃、
    不清空内存队列。已停止任务不再自动启动、重置受全局自动开始约束、等待停止清理索引确定化（对齐 6.6.0 语义）。
  - **「不再提示」**：通知卡片支持「不再提示」按钮，抑制列表持久化到设置（旧 `Settings.json` 兼容），可重复的
    低优先级提示不再打扰。
  - **队列多任务交互**：定位输出支持多选（输出缺失回退输入、异步不卡 UI、失败明细）；复制命令行以单换行分隔并
    提示数量；右键未选中行先选中。
  - **范围说明**：上游 6.6.0 的 Windows/DirectX 图形后端切换等不涉及；LakeUI 更新按用户指示暂不跟进。
  - **验证**：`test --workspace` **970 passed / 0 failed / 6 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,771,416 字节（≈41.7 MiB）**（`FreeFUI 0.6.5`），release `--self-test` **7.3s** 全通过；
    40 页深色矩阵 + 6 张浅色截图已按 v0.6.5 重拍。
- **v0.6.4**（2026-11-24，删除转译辅助 + 缺字形修复）：
  - **删除「转译辅助」设置页与「覆盖参数传递」功能**：该功能源自原项目为多平台兼容所做，本项目本身即解决跨平台问题，
    已无用处。删除设置页（设置导航现为 **4 页**：界面显示/性能调度/功能设定/高级）、`override_args_transfer` 设置字段
    与队列命令的 `<args>` 覆盖逻辑；旧 `Settings.json` 中的该键被容忍忽略（不丢其它配置、重存不写出）。ffmpeg 缺失
    提示改指「功能设定」；截图矩阵 **42→40 页**：删除转译辅助页（`settings-transcode.png`）并清理失效的 `settings/about` 重复截图路由（`settings-about.png`）。
  - **缺字形符号修复**：自定义滤镜列表的删除按钮与排序页提示文案中的 `✕` 在捆绑字体 HarmonyOS Sans SC 中缺字形
    （渲染不可见），改为字体可渲染的 `×`。
  - **验证**：`test --workspace` **935 passed / 0 failed / 4 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,666,656 字节（≈41.6 MiB）**（`FreeFUI 0.6.4`），release `--self-test` **7.5s** 全通过；
    40 页深色矩阵 + 6 张浅色截图已按 v0.6.4 重拍。
- **v0.6.3**（2026-11-24，项目定位修正 + 通知排版修复）：
  - **项目定位修正**：FreeFUI 是 **FFmpegFreeUI（3FUI）的跨平台重实现**——因原项目跨平台支持不足而创建，
    由第三方开发者维护（**非原作者、非官方项目**）；参考原项目公开源码与界面/交互行为，用 Rust + egui 独立重写，
    **不直接使用原项目代码，也不使用其 UI 架构（LakeUI）**。README / 关于页 / LICENSE / THIRD-PARTY-NOTICES
    同步此说明，并修正 v0.6.0 文案中「独立项目、与任何既有项目无关联」的错误表述。
  - **通知浮层排版修复**：通知卡片改用字体实际度量排版（图标固定列 16 + 间距 8、图标与正文首行**基线对齐**、
    正文列固定、单行正文垂直居中、卡片高度=上下内边距+内容高度），修复此前文字整体下移、图标与文字不齐、
    卡片偏高与叠放间距漂移；最多四行省略保留。图标改用捆绑字体真实存在的字形（`√ / ! / i / ×`；
    旧 `✓ / ✕` 缺字形 → 图标不可见且不同等级列宽不一）。
  - **验证**：`test --workspace` **936 passed / 0 failed / 4 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,675,096 字节（≈41.7 MiB）**（`FreeFUI 0.6.3`），release `--self-test` **7.5s** 全通过；
    42 页深色矩阵 + 6 张浅色截图已按 v0.6.3 重拍（关于页/起始页/浮层演示页变化）。
- **v0.6.2**（2026-11-24，功能与 UI 修复）：
  - **质量评测 VMAF AUTO 显示修复**：AUTO 项内部以默认模型作占位，此前下拉行误显示占位模型名；现 AUTO 行只显示
    「AUTO」（不再显示占位模型名/版本胶囊），并补 `model_row_label` 单测。**AUTO 选择逻辑本身正确**：评测时按每个
    原视频的分辨率/帧率/HDR 用 `select_auto_vmaf_model` 选 V1/HDR，同档无 V1 回退 V0 NEG，并在结果注明；
    不会固定使用默认模型。
  - **设置页「关于」去重**：删除软件设置二级导航的「关于」页，关于信息只保留主导航「关于」一处；设置导航现为
    **5 页**（界面显示/性能调度/功能设定/转译辅助/高级）。
  - **Intel GPU 性能监控**：新增 Intel 显卡支持（i915/xe）——检测 `/sys/class/drm` vendor `0x8086`、pci.ids 取名
    （回退「Intel 显卡（驱动）」）、同 PCI 设备去重、render 节点优先；利用率用 `rc6_residency_ms` 两次差分估算
    （首次 0、0–100、无数据降级「不可用」）；i915 dGPU 专用显存读 sysfs；共享内存由 fdinfo `drm-memory-*` 按
    client-id 聚合（失败静默 0）；UI 显示名称/利用率表盘/共享+专用显存/温度功耗（可选）/rc6 估算说明；GPU 数据来源
    下拉与默认卡匹配支持 Intel；tooltip 改为「内置监控：NVIDIA（nvidia-smi）/AMD（sysfs）/Intel（i915/xe sysfs + fdinfo）」。
    本机实测 Meteor Lake-P [Intel Arc Graphics] 可被检测，连续采样 0.0% → 97.5%，监控页显示 GPU 利用率；
    未确认项见「已知限制」。
  - **验证**：`test --workspace` **933 passed / 0 failed / 4 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,680,128 字节（≈41.7 MiB）**（`FreeFUI 0.6.2`），release `--self-test` **7.5s** 全通过；42 页深色矩阵 + 6 张浅色截图已按 v0.6.2 重拍（监控页显示 Intel GPU）。
- **v0.6.1**（2026-11-23，小修版本）：三项界面修正。
  - **集成工具导航**：删除「占位项」，导航为 6 个工具页 + 2 个分隔（无占位项）。
  - **背景行为**：深色模式改为**纯色背景**（不再绘制背景图）；浅色模式保留背景图；背景绘制新增主题判定与测试。
  - **质量评测布局**：刷新/取消按钮与「选择 VMAF 模型」控件**垂直对齐**（空出标签行高度，与下拉控件同一水平线）。
  - **验证**：`test --workspace` **923 passed / 0 failed / 3 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,613,088 字节（≈41.6 MiB）**（`FreeFUI 0.6.1`），release `--self-test` **7.5s** 全通过；
    42 页深色矩阵（起始页/工具页变化）与 6 张浅色截图重拍。
- **v0.6.0**（2026-11-23，界面整理改版）：界面与项目信息整理。
  - **导航与页面**：集成工具/软件设置二级导航改为与参数面板一致的**贴边布局**（页框架 padding 0、内容区 20px）；
    主导航旧占位项改为「关于」，关于页重写为项目信息（版本/MIT/第三方依赖/字体/外部 FFmpeg/快捷键/数据目录）；
    起始页重写为文档与资源、版本与 ffmpeg、变更日志（v0.1–v0.6），删除外部项目链接/更新/系列产品/水印；设置导航精简为 **6 页**（界面显示/性能调度/功能设定/转译辅助/高级/关于；v0.6.2 起关于移出设置，共 5 页；v0.6.4 起删除转译辅助页，现为 4 页）。
  - **主题/监控**：主题三项仅「跟随系统 / 浅色模式 / 深色模式」（默认深色，无括号说明）；监控 GPU 数据来源改名「内置监控」。
  - **核心/CLI 清理**：自动命名兼容后缀改为 `_compat`（枚举 `AppendCompat`、预设 JSON 键「附加_兼容后缀」+旧键导入兼容；旧标识仅保留导入兼容）；
    日志前缀 `[FreeFUI]`；passlog `freefui-passlog-*`；CLI 新参数 `--preset-file/--in-point/--out-point`
    （旧别名隐藏兼容）；`PRODUCT_SUBTITLE` 改为中性的产品形态描述。
  - **验证**：`test --workspace` **922 passed / 0 failed / 3 ignored**；fmt 0 diff；clippy 0；e2e 7 段全绿；
    release 二进制 **43,623,128 字节（≈41.6 MiB）**（`FreeFUI 0.6.0`），release `--self-test` **7.7s** 全通过；
    42 页深色截图矩阵 + 6 张浅色截图全部重拍。
- **v0.5.0**：新增可视化媒体流选择器（视频/音频/字幕勾选、流映射写回、超时/取消处理）；截图矩阵 42 页；
  测试 915/0/3。
- **v0.4.4**：VMAF 运行时模型验证、候选去重与原子写审计；设置/起始页/媒体信息/性能监控/4 个滤镜弹窗收尾。
- **v0.4.3**：Palette 化主题与深色/浅色/跟随系统三模式；DPI/窄窗/截图验证。
- **v0.4.2**：参数面板 15 页统一平铺骨架与 13 个弹窗尺寸；设置/队列/工具/媒体/监控等页面布局统一与调整。
- **v0.4.1**：设计器布局提取工具链；窗口/标题栏/导航/通知/模态外壳实现与验收。
- **v0.4.0**：队列持久化/静默恢复/断开态/退出 Detach 语义、公平调度、设置页接线。
- **v0.3.x**：审计修复、队列/工具/设置补强。
- **v0.2.0**：移除远程调用，聚焦本地转码工作流。
- **v0.1.x**：首个可运行版本与文件选择器、队列实时信息、原生对话框、质量参数下拉等迭代。
