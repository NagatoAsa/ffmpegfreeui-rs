# ffmpegfreeui-rs

简体中文、跨平台的 **FFmpeg 图形界面**，使用 Rust + egui 编写。它把「加入文件 → 调整参数 → 存取预设 →
加入编码队列 → 编码与监控」串成一条完整工作流，让日常转码与压制不必再记忆命令行参数。

本项目是 FFmpegFreeUI（3FUI）的独立跨平台重实现，由第三方开发者维护，**非原作者、非官方项目**。

[![Release](https://img.shields.io/github/v/release/NagatoAsa/ffmpegfreeui-rs)](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

## 功能概览

| 模块 | 能力 |
| --- | --- |
| 核心转码 | 支持普通编码、按时间区间编码与两遍编码；自动命名与输出冲突检测。 |
| 参数面板 | 输出、解码、编码器、画面、质量、色彩、音频、剪辑与滤镜等分组；常用滤镜弹窗；参数总览实时联动；可视化媒体流选择器支持多选（Ctrl/Shift 范围、拖动框选、Ctrl+A）与列表内 Tab 语义；画面区域弹窗支持真实画面预览与鼠标框选。 |
| 预设系统 | 内置预设与用户预设，JSON 导入导出；可保存为新预设或覆盖当前预设，用户预设支持拖拽排序。 |
| 编码队列 | 并发调度、暂停/恢复/停止、进度与日志；日志可复制或导出为独立文件；重启后恢复未完成的任务。 |
| 编码器与基准测试 | 内置视频/音频编码器与容器能力信息；支持用合成片源对编码器做基准测试。 |
| 集成工具 | 合并、混流、抽流、VMAF 质量评测、比特率分析、Whisper 字幕命令生成。 |
| 媒体与监控 | ffprobe 媒体信息；内嵌调试播放器（窗口内画面、后台音频、进度拖动）；CPU / 内存 / GPU 性能监控（Linux 与 Windows 均使用系统原生接口）。 |
| 设置与外观 | 简体中文界面，跟随系统 / 浅色 / 深色主题，DPI 缩放，自定义数据目录；编码期间可阻止系统休眠或显示器关闭；支持单实例（Linux 本地套接字 / Windows 本机回环端口，默认端口按用户身份派生）。 |
| 键盘操作 | 主要交互面可仅用键盘完成：Tab/Shift+Tab 焦点遍历与可见焦点环，列表/表格方向键与 Home/End/PageUp/PageDown 导航，Enter/Space 主操作，Shift+F10 打开菜单，拖拽排序可用 Alt+↑/↓ 替代；媒体流选择器支持多选与列表内 Tab 切换勾选。有意例外见「已知限制」。 |

## 截图

| 起始页 | 编码队列 |
| --- | --- |
| ![起始页](docs/screenshots/page-start.png) | ![编码队列](docs/screenshots/page-queue.png) |
| **参数面板 · 参数总览** | **集成工具** |
| ![参数总览](docs/screenshots/param-overview.png) | ![集成工具](docs/screenshots/page-tools.png) |
| **性能监控** | **浅色主题** |
| ![性能监控](docs/screenshots/page-monitor.png) | ![浅色主题](docs/screenshots/theme-light-start.png) |

更多界面截图（含 150% 缩放与浅色组合）见 [docs/screenshots/](docs/screenshots/)。

## 下载与安装

从 [GitHub Releases](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases) 下载对应平台的压缩包，
解压后运行 `ffmpegfreeui-rs`（Windows 为 `ffmpegfreeui-rs.exe`）。各版本的变更记录也发布在 Releases 页面。

程序**不捆绑 FFmpeg**，运行前需要自行安装 `ffmpeg` 与 `ffprobe`（调试播放器可选 `ffplay` 用于音频）。
FFmpeg 的许可证取决于你实际安装的构建，请自行确认使用场景符合其许可。

| 平台 | 支持状态 |
| --- | --- |
| Linux（x86_64 / arm64） | 主要开发与实机验证平台，支持 X11 与 Wayland；x86_64 为实机验证，arm64 提供交叉构建产物、尚未实机验证。 |
| Windows（x86_64 / arm64） | 一等支持目标，构建、平台集成与发布与 Linux 并行；x86_64 已在实机验证单实例（默认端口按用户身份派生）、第二实例参数转发与端口覆盖、编码队列暂停/恢复/停止与断开态恢复、关窗后任务继续（Detach）、退出与重启后的设置/队列恢复、中文与空格路径、GPU 整卡与逐引擎监控、处理器亲和（子进程掩码生效）、系统状态保持的持有与释放、「在文件夹中定位」选中目标文件、失败输出进回收站（可写回收站时真实回收，低完整性会话如实回退并提示已永久删除）。仍为部分验证或未验证：同机多用户端口隔离、逐进程 GPU、多显示器、系统缩放 125%/150%、Windows ARM64，逐项见功能矩阵。 |
| macOS（arm64 / x86_64） | 实验性支持；发布工作流 CI 已构建 arm64 原生与 x86_64 交叉产物，构建未签名，首次启动可能被 Gatekeeper 拦截；运行时未实机验证（含系统状态保持与部分监控能力）。 |

平台差异与逐项验证状态见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)。
macOS 若被 Gatekeeper 拦截，可对解压后的程序执行
`xattr -dr com.apple.quarantine ffmpegfreeui-rs` 后再启动。

## 快速开始

1. 安装 FFmpeg，并确认 `ffmpeg -version` 可用；也可以在「软件设置 → 功能设定」中指定程序路径，或用 `--ffmpeg` / `--ffprobe` / `--ffplay` 仅对本次运行覆盖路径。
2. 启动程序：

   ```bash
   ./ffmpegfreeui-rs
   ./ffmpegfreeui-rs --data-dir ./data   # 指定数据目录
   ./ffmpegfreeui-rs --help              # 查看全部启动选项
   ```

3. 在「准备文件」页加入输入文件，选择或调整预设参数，然后加入编码队列开始编码。

### 数据目录与设置

默认数据目录是可执行文件同目录下的 `data/`，其中保存 `Settings.json`、`QueueTasks.json`、预设目录与日志缓存；
可用 `--data-dir` 指定其他目录。整个数据目录可以备份或迁移，设置与预设都随它一起移动。

## 从源码构建

需要 **Rust stable** 与系统 C 工具链（Linux / macOS 通常已具备 `cc`；Windows 使用 MSVC 构建工具）。

```bash
cargo build --release -p ffmpegfreeui-rs-app
```

产物为 `target/release/ffmpegfreeui-rs`，debug 构建的产物在 `target/debug/`。

> 仓库内的构建脚本以类 Unix shell 为前提；Windows 原生环境请使用等价的 `cargo` 命令，
> 或直接使用 CI 与 Release 产物。环境依赖与开发约定见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 已知限制

- **外部 FFmpeg 依赖**：不捆绑 FFmpeg，可用编码器与滤镜取决于你安装的 FFmpeg 版本和组件。
- **Windows**：单实例（默认端口按用户身份派生，可用 `FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT` 覆盖）、
  第二实例参数转发、编码队列暂停/恢复/停止与断开态恢复、关窗后任务继续（Detach）、退出与重启后的
  设置与队列恢复、中文与空格路径、GPU 整卡与逐引擎监控、处理器亲和（子进程掩码生效）、
  系统状态保持的持有与释放、「在文件夹中定位」选中目标文件、失败输出进回收站（可写回收站时真实回收；
  应用处于低完整性会话时如实回退为永久删除并在日志里说明，不再误报为回收站）已在 Windows x86_64 实机验证。
  仍为部分验证或未验证：同机多用户端口隔离（需第二个可交互登录用户）、逐进程 GPU 监控（监控页为整卡 +
  逐引擎）、多显示器、系统缩放 125%/150% 的真实系统 DPI 切换、Windows ARM64。
- **Windows v0.10.2 / v0.10.3 运行时复核**：以下改动目前只有 Linux 纯逻辑单测与 Windows 目标
  交叉编译证据，**待 Windows 实机复核**，不构成 Windows 运行时验证结论：
  - v0.10.2：暂停/恢复整树稳定化、处理器亲和回读判定、交互终端错误提示；
  - v0.10.3：失败输出进回收站的成功判定收严（必须有该文件的 `$I` 元数据证据，整卷回收站条目/
    字节增量仅作诊断）、令牌用户与完整性 SID 读取的缓冲区边界校验、回收站清理线程 panic 与
    真正超时在诊断中区分。
  本页「Windows」条目所列实机结论对应 v0.10.1 交接构建（2026-12-12）。
- **Linux arm64**：仅提供交叉构建产物，尚未实机验证。
- **macOS**：实验性支持、构建未签名，原生 GPU 监控尚未实现；发布工作流 CI 已构建 arm64 原生与
  x86_64 交叉产物，运行时未实机验证（含系统状态保持与单实例）。
- **系统字体**：设置中的全局字体仅 Linux 通过 fontconfig 加载；Windows/macOS 暂不支持系统字体加载，
  回退到捆绑的 HarmonyOS Sans SC。
- **Wayland 拖放**：Wayland 原生后端不支持从文件管理器拖放文件；请使用「浏览文件/文件夹」、粘贴路径，
  或切换到 X11 / XWayland。
- **调试播放器**：视频在应用窗口内嵌播放，音频由后台 `ffplay` 输出，不弹出外部播放器窗口；
  画面按固定解码尺寸缩放显示，音画同步为尽力而为，未安装 `ffplay` 时只播放画面。
- **系统状态保持**：依赖系统能力（Linux `systemd-inhibit`、macOS `caffeinate`、Windows 系统接口）；
  命令或权限不可用时自动降级为不阻止休眠，并提示一次。
- **单实例**：Windows 使用本机回环端口，默认端口按用户身份稳定派生；可用
  `FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT` 覆盖（非法值回退派生端口，覆盖与回退均已实机验证）；
  「同机多用户同时运行互不干扰」的隔离设计尚未在双用户环境实机确认。
- **GPU 监控为尽力而为**：驱动缺失、权限不足或不支持的设备会显示「不可用」并自动降级。
- **编码器基准测试**：没有首帧时会触发超时保护，极慢的硬件编码器可能被提前终止。
- **任务日志选择模式**：超大日志首次进入「选择文本」会有一次性的布局开销，默认的虚拟化视图不受影响；
  导出日志写入当前任务与当前显示模式过滤后的内容。
- **键盘操作**：主要交互面可仅用键盘完成（Tab/Shift+Tab、方向键与 Home/End/PageUp/PageDown、
  Enter/Space、Shift+F10 菜单、拖拽排序的 Alt+↑/↓ 替代）；媒体流选择器支持多选与列表内 Tab 切换勾选。
  仍有意的鼠标专用项：任务日志文本选区、系统级文件拖放、只读图表/波形可视化、慢速点击重命名；
  画面区域框选以鼠标拖拽为主，键盘可聚焦预览后用方向键移动、Ctrl+方向键缩放选区。

## 参与贡献

- 开发环境与提交流程：[CONTRIBUTING.md](CONTRIBUTING.md)
- Bug 与功能建议：[Issue 模板](https://github.com/NagatoAsa/ffmpegfreeui-rs/issues/new/choose)
- 使用问题与参数交流：[Discussions](https://github.com/NagatoAsa/ffmpegfreeui-rs/discussions)
- 安全漏洞：请勿公开披露，按 [SECURITY.md](SECURITY.md) 私密报告
- 社区行为准则：[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## 许可与第三方

本项目代码以 **MIT** 许可发布，见 [LICENSE](LICENSE)。

第三方依赖、参考项目与字体的许可见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。
运行时使用的 FFmpeg 是独立程序，其许可（可能为 LGPL 或 GPL 等）由你安装的构建决定。
