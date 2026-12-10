# FreeFUI 功能矩阵

本文件列出 FreeFUI（v0.6.12）已实现的功能、验证方式与已知差异。状态图例：
**✅ 已实现并验证** · **🟡 部分实现 / 在途** · **⬜ 未实现** · **🔀 有意的行为差异**（平台/设计取舍）。

相关文档：[README](../README.md) · [测试指南](TESTING.md) · [第三方声明](../THIRD-PARTY-NOTICES.md) ·
[截图目录](screenshots/)

## 1. 总览

| 领域 | 状态 | 说明 |
| --- | --- | --- |
| 核心转码与命令生成 | ✅ | 预设 188 字段、九桶顺序阶段化命令、二压/时长探测、`argv` 直接执行、真实 ffmpeg 集成测试 |
| 参数面板（15 子页） | ✅ | 全部实装（含附加内容/自定义参数/帧服务器），参数总览实时联动 |
| 参数面板弹窗（13 个滤镜弹窗） | ✅ | 抽帧/插帧/FRUC/超分/降噪/锐化/颗粒/平滑/扫描/翻转/烧字幕/动态模糊/画面区域 |
| 预设系统 | ✅ | JSON 导入导出、校验、规范化、内置预设、排序文件、原子存储 |
| 编码器数据库 | ✅ | 视频/图片 **74 项**、音频 **39 项**、分类 30；容器能力表、自定义编码器 |
| 编码队列 | ✅ | 状态机/并发/暂停恢复停止/进度/日志（进度日志独立上限/「进度日志」模式/单行截断）；`QueueTasks.json` 持久化（主/备双写、损坏归档/NUL 容错/重复 ID 校验）、启动静默恢复、断开态、公平调度、退出 Detach；多任务批量定位；失败引导+今日/本月免打扰 |
| 集成工具（6 页） | ✅ | 合并/混流/抽流/质量评测（VMAF 运行时模型）/比特率分析/Whisper 命令生成；二级导航 6 个工具页 + 2 个分隔（无占位项） |
| 媒体与监控 | ✅ | ffprobe 媒体信息、外部播放器、/proc+/sys 性能监控；**NVIDIA / AMD / Intel（i915/xe）** |
| 软件设置 | ✅ | **4 页**（界面显示/性能调度/功能设定/高级）；「关于」只保留在主导航；即时生效 |
| 主题与视觉 | ✅ | v0.6.1：跟随系统 / 浅色模式 / 深色模式（默认深色）；**深色纯色背景，浅色保留背景图**（主题判定 + 测试）；Palette token；DPI 1.0–1.5；HarmonyOS Sans SC 内置字体 |
| 外壳与导航 | ✅ | 自绘标题栏、侧栏导航（v0.6.0 二级导航贴边布局）、通知（含「不再提示」持久化）、模态、错误引导（今日/本月/永久免打扰）、截图模式、单实例 |
| 起始页 / 关于 | ✅ | 起始页含文档资源/版本与 ffmpeg/变更日志；关于页含版本/MIT/第三方依赖/字体/外部 FFmpeg/快捷键/数据目录 |
| 可视化媒体流选择器 | ✅ | 视频/音频/字幕勾选、流映射写回、超时/取消 |
| CLI / 自检 | ✅ | `--data-dir`/`--screenshot`/`--page`/`--self-test`/`--version`、端到端脚本 |

## 2. 核心转码

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 阶段化命令生成（普通/取时长/二压） | ✅ | `crates/core` 黄金快照 + 单元测试 | 无 |
| 九桶顺序与三层转义 | ✅ | 快照测试、非法路径/中文/空格用例 | 无 |
| 自动命名与冲突检测 | ✅ | 单元测试 + e2e | 无 |
| `argv` 直接执行（不经 shell） | ✅ | `platform::process` + e2e | 无 |
| 失败输出清理 | ✅ | 引擎测试 + 集成测试 | 仅删除本任务本次创建的文件 |
| 预设扩展字段 | ✅ | 单元测试 | 写入 `_freefui` 独立命名空间 |

## 3. 参数面板与预设

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 15 个子页 + 13 个滤镜弹窗 | ✅ | 40 页截图矩阵、UI 测试 | 逐控件顺序/宽度微调仍在后续 |
| 统一平铺骨架（标题/分组/42 高行/22×22 复选） | ✅ | UI 测试 + 截图 | 可编辑下拉以 ComboBox 近似 |
| 参数总览实时联动 | ✅ | UI 测试 | 无 |
| 预设导入/导出/校验/迁移 | ✅ | 单元测试 + 前端集成 | 无 |
| 自定义参数（positional/full/stream） | ✅ | 命令快照测试 | 无 |

## 4. 编码队列

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 并发/暂停/恢复/停止/进度/日志 | ✅ | engine 测试 + 真实集成 + e2e | 无 |
| `QueueTasks.json` 持久化/静默恢复 | ✅ | 持久化单测 + 重启验证 | 使用英文键独立 schema |
| 断开态身份校验（/proc starttime+boot_id） | ✅ | 单元测试 + 手动重启/杀进程 | Linux 优先 |
| 退出 Detach（不杀任务、重启恢复） | ✅ | e2e + 手动 | 平台 detach 约 2s 最坏 |
| 公平调度/完成后自动调度 | ✅ | engine 测试 + e2e | 无 |

## 5. 集成工具

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 合并 / 混流 | ✅ | 真实 e2e + 一致性校验测试 | 工具亲和性仅入队工具（合并/混流/Whisper）生效 |
| 抽流 | ✅ | e2e | 无 |
| 质量评测（VMAF、运行时模型） | ✅ | 真实 ffmpeg 门控 + 逐模型验证 | 部分模型依赖本机 FFmpeg 构建；v0.6.6 起对齐改为等比缩放+补黑、失败隔离（非 HDR 显示「非HDR」）、精准取段；**VMAF 分数/帧数会变**；AUTO 行只显示「AUTO」 |
| 比特率分析 | ✅ | 单元/集成测试 | 无 |
| Whisper 命令生成 | ✅ | 单元测试 | 需要本机 FFmpeg 含 `whisper` 滤镜 |

## 6. 媒体、监控与设置

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| ffprobe 媒体信息（结构化+原始） | ✅ | 单元测试 + 截图 | 原始输出为 JSON（保留工具调用） |
| 外部播放器 | ✅ | e2e / 手动 | 不嵌入窗口 |
| 性能监控（CPU/GPU/内存） | ✅ | 单元测试 + 手动 | **Windows：DXGI+PDH+NVML（三厂适配器/逐引擎/显存/温度/功耗，无 nvidia-smi）**；**Linux：原生 GPU provider（NVML `.so` / amdgpu sysfs / i915+xe fdinfo+rc6，无子进程）**；无 GPU 时降级；macOS 未支持；系统级监控（无进程级/每引擎拆分，Windows 已有逐引擎；NVIDIA 无逐引擎，AMD 仅 3D；**Intel Linux 仅 VCS 汇总（解码+编码共用）+ VEBOX，无独立编码百分比**） |
| 软件设置 4 页 | ✅ | UI 测试 + 截图 | 系统状态项未实现（占位）；关于信息只在主导航 |
| 主题/DPI | ✅ | 18/18 DPI 截图 + 浅色 6/6 | 150% 队列用压缩列；150%+浅色组合未单独截图 |

## 7. 外壳、导航与交互

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 窗口 1184×661 居中 + 自绘标题栏 | ✅ | UI 测试 + 截图 | 多显示器居中仅单屏验证 |
| 标题栏实时状态（CPU/RAM/GPU） | ✅ | 单元测试 | RAM 为 Linux 近似口径 |
| 侧栏导航（搜索/高亮/指示条） | ✅ | UI 测试 + 截图 | 无 |
| 通知（触发控件锚定/超时/ESC） | ✅ | UI 测试 | 零散调用点未全部锚定 |
| 模态（确认/错误） | ✅ | UI 测试 | 无 |
| 截图模式 / 40 页矩阵 | ✅ | `scripts/screenshot.sh --all` | 40 页深色 + 6 张浅色 |

## 8. 媒体流选择器

| 功能 | 状态 | 验证方式 | 已知差异 |
| --- | --- | --- | --- |
| 流探测（ffprobe 文本解析） | ✅ | 单元测试 + demo | 真实多轨样本验证有限 |
| 模态 UI（三组列表/全选/重置/确认/拖放） | ✅ | UI 测试 + 截图 | 键盘勾选/导航与整行选中态未实现 |
| 超时/取消/关窗进程清理 | ✅ | 单元测试 + 手动 | 30s 超时、SIGKILL 进程组 |
| 流映射写回 | ✅ | 单元测试 + e2e | 无 |

## 9. 平台与范围

| 项目 | 状态 | 说明 |
| --- | --- | --- |
| Linux（X11/Wayland） | ✅ | 主要验证平台；Wayland 原生拖放暂不支持 |
| Windows / macOS | 🟡 | Windows x64/arm64 构建与基础运行已支持（CI 产物 + 进程控制）；macOS 实验性（未签名）；平台细节持续补齐 |
| 外部 FFmpeg | ✅（依赖） | 不捆绑；用户自备，许可取决于其构建 |
| 日志导出文件 | ⬜ | 支持复制/清空，暂不导出独立文件 |
| 完整键盘无障碍 | 🟡 | 媒体流选择器等局部未实现完整键盘导航 |
| 剩余审计 P2 项 | 🟡 | 非 v0.5.0 范围，后续版本计划跟踪 |

## 10. 验证与证据

- 自动化：`scripts/test.sh`、`scripts/e2e.sh`；2026-12-10 基线 **1073 passed / 0 failed / 6 ignored**（v0.6.12）。
- 截图：40 页深色矩阵（`docs/screenshots/page-*.png`、`param-*.png`、`settings-*.png`、`tools-*.png` 等）
  + 6 张浅色主题截图；详细说明见 [TESTING.md](TESTING.md)。
- 手工/专项验证：DPI 1.0/1.25/1.5、窄窗 1184×661、VMAF 运行时模型、队列重启/恢复、媒体流选择器超时/取消。

## 11. 近期变更

### v0.6.12（ffmpeg 路径热重载 / Intel 监控引擎口径）

- 设置页运行中修改 ffmpeg/ffprobe 路径后，新任务立即使用新路径；修复「界面显示新路径、实际仍 spawn 启动时旧
  ffmpeg」的问题（`PlanProvider::update_programs` + platform `CorePlanProvider` 的 `RwLock` 热更新）。
- 错误引导区分「缺少解码器」（如 Fedora ffmpeg-free 无 HEVC）与硬件初始化失败；启动/失败日志补充实际路径与最近日志。
- Intel Linux 监控口径修正：i915/xe 的 VCS `video` 为解码+编码共用、`video-enhance` 为 VEBOX 视频增强，
  新增 `EngineKind::VideoEnhance`；UI 显示「视频编解码」+「视频增强」，不再把「视频编码」误显示为 0%。
- 验证：**1073 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、release **44,197,752 B**、self-test 7.5s。

### v0.6.11（错误弹窗/参数总览/身份信息修复）

- 错误提示浮层不再闪烁（入场动画只在新内容首次出现时淡入）。
- 参数总览双栏全高、各自滚动；关于页开发者/项目主页与 Cargo/License 作者更新为 NagatoAsa。
- 硬件编码失败提示补充驱动/设备权限/软件编码器建议。

### v0.6.10（Linux 原生 GPU provider）

- `gpu/linux.rs`：sysfs 适配器枚举（PCI BDF/去重/虚拟卡过滤）、NVIDIA NVML `.so`、amdgpu sysfs、
  i915/xe fdinfo+rc6；`Monitor` 统一走 `GpuSampler`/`SystemSample.gpu_engines`。
- 删除 Linux 产品路径 `nvidia-smi`；新增 21 个测试（provider/monitor/NVML 坏路径/产品路径契约）。
- 验证：Linux **1067 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、release **44,199,552 B**、self-test 7.3s。

### v0.6.9（Windows 原生 GPU 遥测 + 3FUI 监控页）

- **Windows GPU 原生遥测**：DXGI 枚举 + PDH `GPU Engine`/`GPU Adapter Memory` + NVML（N 卡温度/功耗），
  三厂适配器、逐引擎占用、显存/温度/功耗；产品路径不再启动 `nvidia-smi`；虚拟显示器重复适配器自动去重。
- **监控页 3FUI 版式**：内容宽 ≥900 时 40/60 两栏（左 CPU / 右 GPU+内存）；GPU 区 4 张环形表盘
  （视频解码/视频编码/显存/功耗）+ 3 列状态卡（总占用/温度/引擎 3D/Copy/VideoDecode/VideoEncode/Compute）。
- **外部命令清理**：进程树终止改原生 Toolhelp+TerminateProcess（移除 `taskkill`）；打开文件/目录改
  `ShellExecuteW`（移除 `explorer`/`xdg-open` 的 Windows 分支）；完成提示音改 `PlaySoundW`；质量评测
  命令补 `CREATE_NO_WINDOW` 统一入口。
- **验证**：Windows `849 passed / 0 failed / 4 ignored`、fmt 通过、监控页 0 控制台闪窗；Linux CI
  `fmt/clippy/test` 全绿；Linux 采样逻辑未改（原生 GPU provider 待上游接续）。

### v0.6.8（持久化 journal / 多任务日志 Tab / 硬解回退 / UI 打磨）

- **R8 队列 journal v2**：检查点 + 增量 journal、4 MiB/检查点压缩阈值、主/备择新、尾截断忽略、旧全量 JSON
  兼容重建、`.corrupt-*` 归档保留；稳态只追加变化任务，降低写放大。
- **R9 单窗多任务 Tab**：日志窗口多任务 Tab（独立缓存/显示模式/滚动），适配层多任务日志请求；多 viewport 后续。
- **R10 质量评测硬解优先/回退**：`-hwaccel auto` → 失败回退 `-hwaccel none`；CUDA VMAF 失败回退软件
  `libvmaf`；CUDA 输入像素格式修正为 `yuv444p16le`（CUDA 实机待验证）。
- **LakeUI S1–S3**：导航/勾选/开关过渡、浮层/模态入场淡入、spinner 33ms 节流；截图模式关闭动画。
- **验证**：**1038 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段全绿；release **44,125,408 字节**
  （`FreeFUI 0.6.8`）、self-test 7.5s；40 页深色 + 6 张浅色已重拍。

### v0.6.7（Windows 支持 + 跨平台发布）

- **Windows 平台支持**：`platform` 层跨平台化——Job Object 进程树终止、ntdll 暂停/恢复、
  `CREATE_NO_WINDOW` 后台进程、`explorer` 目录定位；单实例在 Windows 允许多开；Windows x64 编译通过。
- **发布矩阵**：Linux x86_64/arm64、Windows x86_64/arm64、macOS arm64/x86_64 共 6 个产物；
  CI 增加 Windows x64/ARM64 与 Linux ARM64 交叉 `cargo check`。
- **验证**：`test --workspace` **1004 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段全绿；
  release **43,891,608 字节**（`FreeFUI 0.6.7`）、self-test 7.5s；40 页深色矩阵 + 6 张浅色截图已重拍。

### v0.6.6（跟进上游 FFmpegFreeUI 6.6.6：VMAF/数据/日志/引导）

- **VMAF R1–R4**：等比缩放+对称补黑对齐（去模型分辨率缩放、奇数边/4:4:4 回退）；失败隔离（非 HDR、AUTO/模型
  准备失败只废 VMAF 项）；精准取段（输入侧 `-ss` + `copyts` + `trim=start_pts` 微秒）；AUTO 4K 阈值
  `max>2560 || min>1440`。**评分会变化**。
- **R5 编码器库/预设**：视频 71→74、音频 35→39、分类 28→30；NVENC/SVT-AV1/AMF/QSV/AAC 参数修正；
  dnxhd/mpeg2video/qoi；内置预设 x264 8bit/10bit 拆分；旧预设未知值兼容。
- **R7 队列日志**：进度日志独立上限（0/100/200/300，默认关闭）、「进度日志」模式、单行截断。
- **R6 错误引导**：队列失败/ffmpeg 缺失引导 + 今日/本月/永久免打扰（与永久「不再提示」共存）。
- **未做（v0.6.8 已完成 R8/R9 第一步/R10）**：R8 journal v2、R9 每任务窗口、R10 硬解回退；LakeUI 不跟进。
- **验证**：`test --workspace` **1004 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段全绿；
  release **43,892,208 字节**（`FreeFUI 0.6.6`）、self-test 7.6s；40 页深色矩阵 + 6 张浅色截图已重拍。

### v0.6.5（跟进上游 FFmpegFreeUI 6.6.0）

- **P1-A 队列持久化加固 v2**：主文件 + `.bak` 双写（fsync）、加载回退、JSON NUL/BOM/空白容错、坏文件归档
  `.corrupt-*` 后可重建、重复 TaskId 校验、保存异常容忍（行为参考上游 6.6.0，独立 Rust 实现）。
- **P1-C「不再提示」**：通知卡片可持久关闭（`Settings.suppressed_notices`，旧配置兼容）。
- **P1-B 多文件定位 + P2-E 交互细节**：队列多选定位（输出缺失回退输入、异步、失败明细、Linux FileManager1 +
  回退打开目录）、复制命令行单换行+计数、右键未选中先选中。
- **P3-F 调度语义**：已停止任务不自动启动、重置受全局自动开始约束、等待停止清理索引确定化 + 回归用例。
- **未跟进**：P2-D 每任务窗口组（UI 架构，待评估）；上游 Windows/DirectX 图形后端与 LakeUI 更新不涉及。
- **验证**：`test --workspace` **970 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段全绿；
  release **43,771,416 字节**（`FreeFUI 0.6.5`）、self-test 7.3s；40 页深色矩阵 + 6 张浅色截图已重拍。

### v0.6.4（删除转译辅助 + 缺字形修复）

- **删除「转译辅助」设置页与「覆盖参数传递」功能**：源自原项目的多平台兼容辅助功能，本项目自身解决跨平台问题后已无用。
  设置导航 **4 页**（界面显示/性能调度/功能设定/高级）；删除 `SettingsPage::Transcode`、该页 UI、`override_args_transfer`
  设置字段与队列命令 `<args>` 覆盖逻辑；旧 `Settings.json` 该键被容忍忽略。ffmpeg 缺失提示改指「功能设定」。
- **缺字形修复**：自定义滤镜列表删除按钮与排序页提示文案的 `✕`（捆绑字体缺字形、不可见）改为 `×`。
- **文档/截图**：截图矩阵 **42→40 页**（删除 `settings-transcode.png`，并清理失效的 `settings/about` 重复截图路由 `settings-about.png`），README/FEATURE-MATRIX/TESTING 同步。
- **验证**：`test --workspace` **935 passed / 0 failed / 4 ignored**、fmt/clippy 0、e2e 7 段全绿；
  release **43,666,656 字节**（`FreeFUI 0.6.4`）、self-test 7.5s；40 页深色矩阵 + 6 张浅色截图已重拍。

### v0.6.3（项目定位修正 + 通知排版修复）

- **项目定位修正**：本项目是 **FFmpegFreeUI（3FUI）的跨平台重实现**——因原项目跨平台支持不足而创建，
  由第三方开发者维护（**非原作者、非官方项目**）；参考原项目公开源码与界面/交互行为，用 Rust + egui 独立重写，
  **不直接使用原项目代码，也不使用其 UI 架构（LakeUI）**。README、关于页、许可与第三方声明同步此定位；
  修正 v0.6.0 文案中「独立项目/与任何既有项目无关联」的错误表述。
- **通知浮层排版修复**：改用字体实际 galley 度量排版（旧实现用 `ui.horizontal` + 估算高度：
  `horizontal` 按 `interact_size.y` 预分配行高，导致图标/正文上下错位、卡片偏高、叠放间距漂移）——
  图标固定列宽 16 + 间距 8，图标与正文首行**基线对齐**，正文列左边界固定，单行正文垂直居中，
  卡片高度 = 上下内边距 + 内容高度；四行省略仍保留。图标改用捆绑字体真实存在的字形
  （`√ / ! / i / ×`；旧 `✓ / ✕` 缺字形 → 占位宽度但不可见且宽度不一致）。
- **验证**：`test --workspace` **936 passed / 0 failed / 4 ignored**、fmt/clippy 0、e2e 7 段全绿；
  release **43,675,096 字节**（`FreeFUI 0.6.3`）、self-test 7.5s；42 页深色矩阵 + 6 张浅色截图已按 v0.6.3 重拍
  （关于页/起始页/浮层演示页变化）。

### v0.6.2（功能与 UI 修复）

- **VMAF AUTO 显示**：AUTO 行只显示「AUTO」，不再显示占位模型名/版本胶囊；补 `model_row_label` 单测。
  自动选型按每个原视频的分辨率/帧率/HDR 选 V1/HDR，同档无 V1 回退 V0 NEG，并在结果注明。
- **设置「关于」去重**：删除设置二级导航「关于」页（仅保留主导航「关于」），设置导航为 5 页。
- **Intel GPU 监控**：新增 i915/xe 支持（vendor 0x8086、pci.ids 取名/去重/render 优先；rc6 差分估算利用率；
  i915 dGPU 专用显存 sysfs；共享内存 fdinfo `drm-memory-*` 聚合；UI 名称/表盘/显存/温度功耗（可选）/
  rc6 说明；数据来源下拉支持 Intel；tooltip 内置监控三厂商）。本机 Meteor Lake-P 实测可检测、采样 0.0%→97.5%。
- **验证**：`test --workspace` **933 passed / 0 failed / 4 ignored**、fmt/clippy 0、e2e 7 段；release **43,680,128 字节**（`FreeFUI 0.6.2`）、self-test 7.5s；42 页深色矩阵 + 6 张浅色截图已重拍（监控页显示 Intel GPU）。

### v0.6.1（小修版本）

- **集成工具导航**：删除占位项，导航为 6 个工具页 + 2 个分隔。
- **背景行为**：深色模式纯色背景（不绘制背景图），浅色模式保留背景图；背景绘制新增主题判定与测试。
- **质量评测布局**：刷新/取消按钮与「选择 VMAF 模型」控件垂直对齐（标签行高度对齐下拉控件）。
- 42 页深色矩阵（起始页/工具页变化）+ 6 张浅色截图重拍。

### v0.6.0（界面整理改版）

- **导航布局**：集成工具/软件设置二级导航改为与参数面板一致的贴边布局（页框架 padding 0，内容区 20px）。
- **页面整理**：主导航旧占位项改为「关于」；关于页重写为项目信息（版本/MIT/第三方依赖/字体/外部 FFmpeg/
  快捷键/数据目录）；起始页重写（文档与资源、版本与 ffmpeg、变更日志 v0.1–v0.6），删除外部链接/更新/系列产品/水印。
- **设置精简**：导航精简为 6 页（界面显示/性能调度/功能设定/转译辅助/高级/关于；v0.6.2 起关于移出设置，共 5 页；v0.6.4 起删除转译辅助页，现为 4 页），删除占位页。
- **主题/监控文案**：主题三项仅「跟随系统 / 浅色模式 / 深色模式」（默认深色）；GPU 数据来源改名「内置监控」。
- **核心与 CLI 清理**：自动命名兼容后缀改为 `_compat`（`AppendCompat`、预设 JSON 键「附加_兼容后缀」+旧键导入兼容；旧标识仅保留导入兼容）；
  日志前缀 `[FreeFUI]`；passlog `freefui-passlog-*`；CLI 新参数 `--preset-file/--in-point/--out-point`
  （旧别名隐藏兼容）；`PRODUCT_SUBTITLE` 改为中性的产品形态描述。
- **截图**：42 页深色矩阵 + 6 张浅色截图全部重拍；页面 id/矩阵数量不变。
