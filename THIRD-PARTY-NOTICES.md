# ffmpegfreeui-rs 第三方依赖与许可声明

> 本文件汇总 ffmpegfreeui-rs 的**字体、图形资源、Rust 依赖与外部程序**的第三方许可信息。
> 项目自身代码许可见 [`LICENSE`](LICENSE)（MIT）。
> 依赖版本以仓库 `Cargo.lock` 为准；更新日期：2026-11-24。

## 1. 字体

| 资源 | 版权/许可 | 说明 |
| --- | --- | --- |
| **HarmonyOS Sans SC Regular**（`assets/fonts/HarmonyOS_Sans_SC_Regular.ttf`） | © 华为技术有限公司（Huawei Device Co., Ltd.），HarmonyOS Sans 字体许可 | 作为界面中文字体随程序分发；许可条款以华为随字体公开发布的许可文档为准（允许在软件中免费使用/分发，不允许单独售卖字体文件）。 |
| **egui/eframe 默认字体**（`epaint_default_fonts` 等，随 egui 一起编译） | `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` 等多许可组合 | egui 自带默认字体（含 Ubuntu 字体与 emoji 等），许可证随 crate 分发，详见上游 `epaint_default_fonts`。本项目在默认字体基础上优先插入 HarmonyOS Sans 作为中文主字体。 |

## 2. 图形与素材

- 程序背景（深色渐变/星空/远山剪影）由代码**程序化生成**，不包含第三方图片素材。
- 界面图标使用 egui 内置图标或程序化绘制；`docs/screenshots/` 中的界面截图由本程序自身生成。
- 测试媒体（lavfi `testsrc2`/`sine`）由 ffmpeg 现场生成，不随仓库分发媒体文件。
- 不包含任何第三方项目的图片、图标或字体资源。

## 3. Rust 依赖

### 3.1 直接依赖（workspace `Cargo.toml` / 各 crate）

| crate | 版本 | 许可 | 用途 |
| --- | --- | --- | --- |
| `eframe` | 0.37.0 | MIT OR Apache-2.0 | GUI 应用框架（wgpu 后端） |
| `egui` | 0.37.0 | MIT OR Apache-2.0 | 即时模式 GUI 库 |
| `egui_extras` | 0.37.0 | MIT OR Apache-2.0 | 表格等扩展控件 |
| `image` | 0.25.10 | MIT OR Apache-2.0 | PNG/JPEG 编解码（截图、用户背景图） |
| `serde` | 1.0.229 | MIT OR Apache-2.0 | 序列化/反序列化 |
| `serde_json` | 1.0.154 | MIT OR Apache-2.0 | JSON（预设/设置/缓存/报告） |
| `regex` | 1.13.1 | MIT OR Apache-2.0 | ffmpeg 输出解析 |
| `thiserror` | 1.0.69 | MIT OR Apache-2.0 | 错误类型定义 |
| `sha2` | 0.10.9 | MIT OR Apache-2.0 | 二压 passlog 文件名哈希 |
| `libc` | 0.2.191 | MIT OR Apache-2.0 | Unix 信号/进程组等系统调用 |
| `crossbeam-channel` | 0.5.17 | MIT OR Apache-2.0 | 线程间命令/事件通道 |

### 3.2 传递依赖

- 完整依赖树与版本锁定见 [`Cargo.lock`](Cargo.lock)（当前共 375 个 package）。
- 主要渲染/窗口依赖：`wgpu` 30.0.1、`winit` 0.30.13、`egui-wgpu` 0.37.0（均为 MIT OR Apache-2.0）；
  X11/Wayland/字体解析等传递依赖同样为 MIT/Apache-2.0 等宽松许可。
- **许可审计结论**（基于 `Cargo.lock` 与本地 registry 解包的 crate `license` 字段统计）：
  - 全部为宽松许可或其组合：MIT、Apache-2.0、MIT OR Apache-2.0、Unicode-3.0、Zlib、
    BSD-2/3-Clause、BSL-1.0、Unlicense、OFL-1.1（字体）、ISC 等；
  - **无 GPL-only / AGPL 编译期依赖**；
  - 个别 crate 为「宽松或含 LGPL」的双/多许可选项（如 `r-efi`、`self_cell`），本项目按其中
    MIT/Apache-2.0 分支使用。
- 各 crate 的完整许可证文本随 crate 源码/发布包提供（cargo registry 或 crates.io 对应版本的
  `LICENSE*` 文件）；如发行二进制包，应按所在发行渠道惯例附带上游许可证文本或链接。

## 4. FFmpeg（外部依赖，不随本项目分发）

- ffmpegfreeui-rs **不捆绑、不链接、不修改** FFmpeg；仅在运行时以**子进程**方式调用用户提供的
  `ffmpeg`/`ffprobe`/`ffplay`（以及可选的 `mpv`）。
- FFmpeg 的许可证取决于用户实际安装的构建：
  - 典型发行版构建为 **LGPL-2.1-or-later**；
  - 若构建包含 `libx264`/`libx265` 等 GPL 组件，则整体为 **GPL-2.0-or-later**，并可能包含
    其它第三方编解码器许可（如 libfdk_aac 等）。
- 用户需自行确保其 FFmpeg 构建、所含编解码器与使用场景符合对应许可证；
  本项目只负责生成参数并启动进程，不改变 FFmpeg 的许可证义务。
- FFmpeg 项目主页：<https://ffmpeg.org/>；许可证说明：<https://ffmpeg.org/legal.html>。

## 5. 参考项目（非直接依赖）

ffmpegfreeui-rs 是 **FFmpegFreeUI（简称 3FUI）的跨平台重实现**，由第三方开发者维护，**非原作者、非官方项目**。
原项目仅面向 Windows + .NET WinForms；本项目因其跨平台支持不足而创建，参考原项目的公开源码与界面/交互行为，
使用 Rust + egui 独立重写。

| 项目 | 许可/版权 | 与本项目的关系 |
| --- | --- | --- |
| **FFmpegFreeUI（3FUI）** | MIT License，Copyright (c) 1059 Studio | 功能、界面信息架构与交互行为的**参考来源**。本项目未直接复制其源代码，也不将其作为依赖或捆绑分发。 |
| **LakeUI** | GPL-3.0-only | 原项目的 WinForms/DirectX UI 框架。本项目**不使用、不链接、不复制**其代码或资源；界面由 egui 重新实现。 |

说明：
- 参考项目 MIT 许可允许在保留版权与许可声明的前提下使用、修改与再发布；本项目自身仍以 MIT 发布，
  并在 `LICENSE`、本文件与 README 中保留来源说明。
- 原项目中的第三方组件（包括 LakeUI 与编码器相关组件）不在本项目中使用；本项目运行时只调用用户安装的 FFmpeg。
- 本项目与 FFmpegFreeUI 官方/作者无隶属、赞助或背书关系，也不代表原项目立场。

## 6. 其它说明

- 本项目的用户可见文案、注释与文档为原创（简体中文）；参数名/枚举名等接口标识符按本项目自身
  的数据格式定义。
- 若发现遗漏的第三方来源或许可问题，请提交 issue，我们会在后续版本补充/修正。
