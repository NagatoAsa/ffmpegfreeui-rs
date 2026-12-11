# FreeFUI 测试与验收指南

> 本文档覆盖本机（无 gcc / home 只读 / Fedora Kinoite）与普通开发机可执行的测试与验收方式。
> 构建环境由 `scripts/cargo.sh` 自动准备（见 `scripts/dev-env/bootstrap.sh` 与 README「构建」）。

## 1. 快速回归（每个任务提交前）

```bash
scripts/test.sh          # cargo fmt --check + clippy -D warnings + 全 workspace 测试
scripts/test.sh --quick  # 跳过 clippy（快速迭代）
```

单项：

```bash
scripts/cargo.sh test -p freefui-core            # core 全部单元/集成测试
scripts/cargo.sh test -p freefui-platform        # platform（进程/监控/引擎适配器/自检二进制）
scripts/cargo.sh clippy --workspace --all-targets -- -D warnings
scripts/cargo.sh fmt --check
```

## 2. 测试与验收全景

| 层次 | 命令 | 说明 |
| --- | --- | --- |
| 静态检查 | `scripts/cargo.sh fmt --check`<br>`scripts/cargo.sh clippy --workspace --all-targets -- -D warnings` | 格式与 lint（clippy 全 target，含测试/二进制） |
| 单元测试 | `scripts/cargo.sh test -p freefui-core` 等 | 预设/编码器数据库/命令生成/进度/日志/队列/工具/probe |
| 集成测试（无外部程序） | `scripts/cargo.sh test --workspace` | 默认全跑；真实 ffmpeg 用例均 `#[ignore]`/环境变量门控 |
| 平台测试 | `scripts/cargo.sh test -p freefui-platform` | 进程控制、监控解析、引擎适配器、ffmpeg 探测 |
| 真实 ffmpeg（门控） | 见 §4 | 队列集成、工具真实命令 |
| 无窗口端到端自检 | `scripts/e2e.sh`（见 §3） | 全链路：命令生成→队列→质量→比特率→混流→抽流 |
| UI 截图 | `scripts/screenshot.sh --all`（见 §5） | 页面矩阵 + 人工审查中文/主题/布局 |
| 发布前检查 | 见 §6 | release 构建 + 二进制冒烟 + 体积/启动时间 |
| 队列持久化/恢复/断开（W3） | 见 §7.1 | `QueueTasks.json`、静默恢复、断开态、Detach、公平调度 |
| 崩溃恢复手动验收（W3） | 见 §7.2 | `kill -9` 后同数据目录重启 → 断开/已停止 |
| 内部开发辅助 | —（不随公开发布） | 本地布局研究工具，不参与发布验收 |
| 外壳验收 | 见 §9 | 标题栏/导航/通知/模态/起始页/关于页常量与截图 |
| U3 参数面板骨架验收 | 见 §10.1 | 平铺骨架/标题/行/复选框/弹窗设计尺寸 |
| U4 页面布局验收 | 见 §10.2 | 分页 padding/设置导航/队列/日志/查看参数/工具/媒体/监控/播放器 |
| U5 主题/视觉 token | 见 §11 | Palette 178 色槽/深色浅色/ThemeMode/导入映射/C6 控件 token |
| U6 覆盖率/DPI/截图 | 见 §12 | coverage/DPI 1.0-1.5/窄窗/浅色+深色截图 |
| v0.4.4 C4/C7/U6 残余 | 见 §13 | VMAF 模型/设置 4 项/起始页/媒体输出/监控下拉/弹窗滑块/原子写 |
| C5 媒体流选择器 | 见 §14 | ffprobe 解析/超时取消/写回/40 页截图 |
| v0.6.0 界面整理改版 | 见 §15 | 导航布局/主题三项/关于与起始页/CLI 新参数/`_compat` |
| v0.6.3 定位修正/通知排版 | 见 §16 | 关于页定位文案/通知浮层对齐与图标可见性 |

**约定**：普通 `cargo test` 不依赖外部程序；与真实 ffmpeg 的用例必须 `#[ignore]` 或用
`FREEFUI_TEST_*` 环境变量门控。

## 3. 无窗口端到端自检（Task 37）

一键验收（真实 ffmpeg，**不允许缺失/静默跳过**）：

```bash
scripts/e2e.sh                       # 默认工作目录 artifacts/self-test（已 gitignore）
scripts/e2e.sh /tmp/freefui-self-test

# 产品内 CLI 入口（等价；不启动 UI、不读写用户数据目录）
./target/release/freefui --self-test artifacts/self-test
```

`scripts/e2e.sh` 会：

1. 构建并运行 `freefui --self-test <目录>`（内部调用 `platform::self_test::run_self_test`，纯后台无窗口）；
2. 自检内容：环境/能力探测（libsvtav1 优先 + aac）→ lavfi 生成 3 个 2s 素材（含中文/空格路径）
   → `core::command::generate_plan` 生成命令 → 编码队列 3 任务、并发 2、暂停第 2 个任务 1s 再恢复
   → PSNR/SSIM 质量评测 → 比特率分析 → 混流 → 抽流；
3. 断言 `<工作目录>/self-test-report.json` 各段 `ok=true`、`queue.pauseProgressFrozen=true`、
   暂停窗口有对照活动、3 个编码输出存在、质量指标齐全。

退出码：全部通过 `0`，任一失败 `1`（并打印失败原因）。

直接运行自检（两种等价入口）：

```bash
scripts/cargo.sh run -p freefui-app -- --self-test artifacts/self-test
scripts/cargo.sh run -p freefui-platform --bin freefui-self-test -- artifacts/self-test
```

> `--self-test` 与 `--data-dir`/`--screenshot` 互斥：自检只使用 `--self-test` 指定目录，
> 不会读写用户数据目录，也不会打开窗口。

### 自检报告结构（`self-test-report.json`）

```json
{
  "version": 1, "tool": "freefui-self-test", "ok": true,
  "durationMs": 7000, "workDir": "...",
  "sections": {
    "environment": { "ok": true, "durationMs": 430,
                     "details": { "ffmpegVersion": "8.1.3", "videoEncoder": "libsvtav1", "audioEncoder": "aac", ... } },
    "prepare":  { "ok": true, "details": { "count": 3, "files": [...] } },
    "queue":    { "ok": true, "details": { "tasks": 3, "maxConcurrent": 2,
                   "pause": { "pausedMs": 1004, "progressFrozen": true, "concurrentActivityEvents": 4 },
                   "pauseProgressFrozen": true, "outputs": [...] } },
    "quality":  { "ok": true, "details": { "metrics": { "psnr": {...}, "ssim": {...} } } },
    "bitrate":  { "ok": true, "details": { "avgKbps": 575.06, "points": 2, ... } },
    "mux":      { "ok": true, "details": { "videoStreams": 1, "audioStreams": 1, ... } },
    "extract":  { "ok": true, "details": { "codec": "aac", ... } }
  },
  "failures": []
}
```

> 说明：libsvtav1 在 flush 前不报告 `time`（`time=N/A`），因此「暂停期间冻结」的判定采用
> 「暂停任务无进度事件 + 其它任务进度活动作为对照（`concurrentActivityEvents`）」而非百分比数值。

## 4. 真实 ffmpeg 集成测试（环境变量门控）

默认 `#[ignore]`，需要真实编码器时手动运行：

```bash
FREEFUI_TEST_FFMPEG=1 scripts/cargo.sh test -p freefui-core \
    --test queue_integration -- --ignored --nocapture
```

可选环境变量：

- `FREEFUI_TEST_FFMPEG_BIN` / `FREEFUI_TEST_FFPROBE_BIN`：ffmpeg/ffprobe 路径（默认 PATH）；
- `FREEFUI_TEST_VIDEO_ENCODER`：编码器（默认 `libsvtav1`；本机 8.1.3 已验证）。

同类真实命令测试（tools 域）：

```bash
FREEFUI_TEST_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test tools_real -- --ignored
```

## 5. UI 截图矩阵

单张截图（`--page` 打开指定页面后截图并退出）：

```bash
DISPLAY=:0 scripts/screenshot.sh docs/screenshots/page-start.png --page start
DISPLAY=:0 scripts/screenshot.sh docs/screenshots/page-queue.png --page queue
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/param-output.png --page preset-panel/output
```

批量矩阵（主页面 + 参数面板/设置/工具子页 + 队列窗口 + 调试 demo 页，共 **40 张**；输出默认 `artifacts/screenshots/`）：

```bash
scripts/screenshot.sh --list            # 列出全部可截图页面 id
scripts/screenshot.sh --all             # 截图到 artifacts/screenshots/
scripts/screenshot.sh --all docs/screenshots
```

`--page` 支持的页面 id：

- 主页面：`start` / `queue` / `queue-log` / `queue-view-params` / `prepare` / `prepare-demo` /
  `probe` / `player` / `monitor` / `tools` / `settings` / `about` / `widgets-demo` / `widgets-demo-overlay`；
- 参数面板：`preset-panel/<sub>`（`overview`/`manager`/`output`/`decode`/`video-encoder`/`frame`/
  `quality`/`color`/`audio`/`clip`/`filter-order`/`custom-args`/`stream-control`/`extras`/`frame-server`）；
- 媒体流选择器：`preset-panel/stream-selector`（v0.5.0 C5，模态截图）；
- 设置：`settings/<sub>`（`interface`/`behavior`/`schedule`/`advanced`；`about` 已移除，关于只保留主导航）；
- 集成工具：`tools/<sub>`（`concat`/`mux`/`extract`/`quality`/`bitrate`/`whisper`）；
- 不可路由窗口：`queue-log`（任务日志窗口 + 演示日志）、`queue-view-params`（查看参数窗口 + 演示任务）、
  `preset-panel/stream-selector`（C5 可视化媒体流选择器窗口 + 多轨演示数据；也可在流控制页设
  `FREEFUI_STREAM_SELECTOR_DEMO=1` 手动截图）；别名：`queue-log-demo`/`queue-log-window`/`queue-params`/
  `queue-view-params-demo` 等价；
- 调试 demo：`prepare-demo`（演示文件列表）、`widgets-demo`/`widgets-demo-overlay`（控件/通知+模态）、
  `filter-order-demo`（演示自定义滤镜；可用 `--page filter-order-demo`）。

截图由程序内 `ctx.request_screenshot` 保存（wgpu 后端；`EFRAME_SCREENSHOT_TO` 仅 glow 支持）。
人工确认：中文无方块、暗色主题、目标页面渲染正确、布局无溢出。`artifacts/` 已 gitignore；
正式截图提交到 `docs/screenshots/`。

11 个滤镜弹窗（参数面板「画面帧」页）的截图由 demo 注入单独生成（非 `--all` 页面矩阵）：
`FREEFUI_DIALOG_DEMO=<key> freefui --screenshot docs/screenshots/dialog-<key>.png --page preset-panel/frame`，
现有 `dialog-*.png` 共 13 张。

**浅色主题截图（v0.4.3，6 张）**：`theme-light-{start,queue,param-quality,settings,tools-quality,monitor}.png`
（`FREEFUI_DATA_DIR=<独立目录>` 下 `Settings.json` 设 `"theme":"light","scale":1.0` 后逐页截图；
深色 40 页矩阵同轮重拍）。

## 6. 发布前检查

```bash
# 1) release 构建（本机无 gcc 环境需先 scripts/dev-env/bootstrap.sh，通常已就绪）
scripts/cargo.sh build --release -p freefui-app

# 2) 二进制冒烟（截图模式自动打开页面→截图→退出）
DISPLAY=:0 timeout 15 ./target/release/freefui \
    --data-dir /tmp/freefui-release-check --screenshot /tmp/freefui-release.png
test -s /tmp/freefui-release.png

# 3) 体积与启动时间
ls -lh target/release/freefui
/usr/bin/time -f '启动耗时 %es' env DISPLAY=:0 timeout 15 \
    ./target/release/freefui --data-dir /tmp/freefui-release-check --screenshot /tmp/freefui-release2.png

# 4) 全量回归
scripts/test.sh
FREEFUI_TEST_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test queue_integration -- --ignored
scripts/e2e.sh

# 5) W3 队列持久化冒烟（GUI，可选但发布前建议）
DISPLAY=:0 ./target/release/freefui --data-dir /tmp/freefui-w3-check
#   加一个长任务并开始 → 关闭窗口确认 → 同数据目录重启 → 队列应恢复为「断开/已停止」
ls -l /tmp/freefui-w3-check/QueueTasks.json

# 6) 内部开发辅助工具（不参与发布验收；仅维护者本地使用）

# 7) 外壳冒烟（见 §9）：启动后检查标题栏/导航，或重拍 page-start
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/page-start.png --page start

# 8) U5/U6 主题/截图（见 §11/§12）：浅色 6 张 + DPI/窄窗
FREEFUI_DATA_DIR=artifacts/u6-data/light scripts/screenshot.sh docs/screenshots/theme-light-start.png --page start
FREEFUI_SCREENSHOT_SIZE=1184x661 scripts/screenshot.sh artifacts/screenshots/u6-narrow-start.png --page start
```

记录：二进制体积、截图模式启动耗时、以上命令是否全绿。
> **v0.7.2 验收基线**：`test --workspace` **1175 passed / 0 failed / 6 ignored**；
> `fmt --check` 0 diff；clippy `--workspace --all-targets -- -D warnings` 0；e2e 7 段全绿；release 二进制
> **44,530,192 字节（≈42.47 MiB）**（`FreeFUI 0.7.2`），`--self-test` **7.6s** 全通过；
> 截图矩阵 **40 页**（深色）+ **6 张浅色** + **13 张滤镜弹窗**（中性数据目录、`/usr/bin/ffmpeg` 重拍）。其余数字为历史基线。
若 release 构建因**团队其他成员未提交的 WIP** 失败，记录具体错误文件并在其提交后重试（不要修改他人代码来绕过）。

## 7. W3 队列持久化/恢复/断开验收（v0.4.0 已完成；v0.6.2 全量回归）

> 版本说明：W3 随 **v0.4.0** 发布；当前 **v0.7.2**（查看参数标题栏覆盖修复）全量回归为
> `test --workspace` **1175 passed / 0 failed / 6 ignored**、fmt 0 diff、clippy 0、e2e 7 段全绿、
> release 二进制 **44,530,192 字节（≈42.47 MiB）**、release `--self-test` **7.6s** 全通过、40 页深色 + 6 张浅色 + 13 张弹窗截图。

### 7.1 自动化（无头）

```bash
# 持久化 DTO/原子写/坏文件保留/版本错误/旧缓存迁移（core 内联单测）
scripts/cargo.sh test -p freefui-core queue::persistence

# 恢复矩阵 / 断开态 / Detach / 去抖保存 / 内部轮询 / 公平调度（core 内联单测）
scripts/cargo.sh test -p freefui-core queue::engine

# 启动静默恢复、退出前保存（失败可取消）、Detach 假 ffmpeg E2E、旧缓存静默迁移（app）
scripts/cargo.sh test -p freefui-app

# 断开行渲染/整行提示、退出确认框逐字、保存失败框、ffplay/mpv 停止（ui，headless）
scripts/cargo.sh test -p freefui-ui --lib

# Detach 停读管道/不杀子进程/Drop 安全/幂等（真实 sh 子进程）
scripts/cargo.sh test -p freefui-platform --test process_contract

# 总回归（含 W3/U1/U2/U3/U4/U5/U6/C4/C7/C5 + L1）：1175 passed / 0 failed / 6 ignored（v0.7.1）
scripts/cargo.sh test --workspace
```

覆盖要点：
- **持久化**：`QueueTasks.json` 往返（189 字段预设）、空队列删文件、坏 JSON/非法 UTF-8/版本不符**报错且保留原文件**、
  原子写无 tmp 残留、旧 `QueuePendingTasks_v6.json` 迁移语义（新 ID/不自动开始）；
- **恢复**：pending/completed/failed/stopped 矩阵；运行中+活 PID → 断开；死 PID/starttime 不匹配 → 已停止；
  恢复不自动开始；恢复期抑制写盘；断开输出大小回填；
- **退出 Detach**：子进程存活、队列立即保存（Running + `restored` 身份）、同数据目录二次启动恢复断开；
  退出前保存失败可取消（UI 流程）；
- **公平调度**：完成位置优先+回绕、手动停止不推进、`完成后自动调度队列`（混流/合并 false、Whisper true）。

### 7.2 手动 `kill -9` 崩溃恢复验收（无头 CI 无法替代）

```bash
# 终端 A：用独立数据目录启动（debug 或 release）
DISPLAY=:0 ./target/debug/freefui --data-dir /tmp/freefui-w3

# 1) 准备文件页加一个较长视频 → 加入编码队列 → 队列页「开始」；
# 2) 确认任务运行中（进度/CPU 有变化），然后直接杀掉主进程：
QUEUE_PID=$(pgrep -f 'freefui --data-dir /tmp/freefui-w3' | head -1)
kill -9 "$QUEUE_PID"
# 可选：确认子进程仍存活（无头环境可用 pgrep -af ffmpeg 观察）

# 终端 B：用同一数据目录重启
DISPLAY=:0 ./target/debug/freefui --data-dir /tmp/freefui-w3
```

预期结果：
1. 启动**无**「已恢复 N 个任务」提示/确认框（静默恢复）；
2. 队列页恢复原任务；运行中任务状态「正在处理」、大小 `xx 断开`、已用 `mm:ss 断开`，
   进度/效率/质量/比特率留空，表格下方显示固定提示（任务还在运行…不允许重连进程）；
3. 该断开任务可「暂停 / 恢复 / 停止」：暂停后 `/proc/<pid>` 状态变 `T`，恢复变 `S/R`，
   停止在宽限期后终止进程组，状态转「已停止」、PID 清空、`QueueTasks.json` 更新；
4. 正常退出：有运行/暂停任务时关闭窗口 → 逐字确认 → 确认后默认 **Detach 不杀任务**；
   同数据目录重启仍恢复为「断开」；
5. 保存失败可取消：把数据目录设为只读（如 `chmod 0555 /tmp/freefui-w3`）后关闭窗口，
   应弹「保存编码队列失败：… 仍要退出吗？」点「否」取消退出（验收后 `chmod 0755` 复原）。

注意：
- 运行中的 ffmpeg 可能因父进程退出 EPIPE **自行退出**（同源行为）；暂停中的进程更可能存活。
  因此「运行中」任务在重启后也可能显示「已停止」，两种结果均属预期；「断开」优先用暂停中的任务验收。
- 崩溃恢复验收必须用同一 `--data-dir`；不要用 `--self-test`（自检使用独立目录/不读写用户队列数据）。
- 坏文件恢复：向 `QueueTasks.json` 写入非法 JSON 后重启 → 应出现错误通知「恢复编码队列失败：…」，
  文件保留且本会话不再覆盖（修复/删除文件后重启恢复）。

### 7.3 W3 相关环境变量

| 环境变量 | 作用 |
| --- | --- |
| `FREEFUI_DATA_DIR` | 指定便携数据目录（验证崩溃恢复时务必使用同一目录） |
| `FREEFUI_TEST_FFMPEG=1` | 启用真实 ffmpeg 集成测试（`--ignored` 用例） |
| `FREEFUI_TEST_FFMPEG_BIN` / `FREEFUI_TEST_FFPROBE_BIN` | 指定 ffmpeg/ffprobe 路径 |
| `FREEFUI_TEST_VIDEO_ENCODER` | 真实测试视频编码器（默认 `libsvtav1`） |
| `FREEFUI_TEST_VMAF_FFMPEG` | 质量评测 VMAF 真实 ffmpeg 测试开关 |
| `FREEFUI_TEST_REAL_FFMPEG` / `FREEFUI_TEST_REAL_REF` / `FREEFUI_TEST_REAL_CAND` | 质量评测真实素材门控 |

> 其余调试/截图钩子（`FREEFUI_PICKER_DEMO`、`FREEFUI_DIALOG_DEMO`、`FREEFUI_WINDOW_CHROME` 等）见 §18。

### 7.4 已知验收边界

- **Windows 未验证**：`process_identity`/`SystemProcessControl` 仍 Linux-only；非 Linux 恢复的运行/暂停任务判「已停止」。
- **Detach 后不收尸**：短命子进程可能成为僵尸直到宿主退出；Linux ffmpeg 可能 EPIPE 自退（见上文）。
- **坏文件会话保护**：`load_error` 会话内禁止自动保存覆盖，需重启后用修复后的文件恢复。
- **恢复失败通道**：`QueueLoadFailed` → UI「恢复失败」Critical 错误模态（标题/正文逐字；W3-4 审查后由
  通知升级为错误模态）；坏文件保留且本会话禁写。
- **legacy 迁移失败保护（W3-6 审查后）**：坏旧缓存迁移失败 → 保留旧文件、本会话不写/不删
  （`QueueSaveFailed`/`QueueLoadFailed`）；空 `tasks=[]` 不迁移、不删旧缓存。
- **退出/停止**：退出统一 Detach（不杀任务）；E2E 停止后轮询 `/proc` 确认进程终止。

## 8. 内部开发辅助工具（不随公开发布）

本仓库保留部分仅维护者本地使用的布局研究/提取脚本（例如 `tools/` 下的辅助工具），
用于内部开发对照，**不参与公开发布构建与验收**，也不作为用户运行前置条件。

公开验收以 §1–§6 的构建、测试、e2e、截图矩阵为准。

## 9. 外壳验收（v0.4.1）

自动化/headless 优先；截图对照 `docs/screenshots/page-start.png` 等 40 页矩阵。

```bash
scripts/cargo.sh test -p freefui-ui --lib          # 外壳/通知/模态/起始页等渲染与纯逻辑测试
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/page-start.png --page start
```

验收项（值以当前代码为准）：
- **窗口**：默认内尺寸 1184×661、最小 1184×661；`NativeOptions.centered` 居中（截图模式不强制居中）。
- **标题栏**：42 高；单串居中「FreeFUI   |   CPU …%   |   RAM …M / …M   |   GPU …% …M」；
  CPU=进程占用/核数、RAM=RSS/提交 MB（Linux 近似口径）；`#303030` 不透明、无底部分隔线；
  图标 x=9（24px + IconPadding 4）；3 个 35×42 按钮、圆角 5、悬停白 α60/按下白 α80、
  关闭红 `#E81123`（悬停 `#C80F1E`）、符号 10px/线宽 2；系统标题栏模式仅发送标题。
- **导航**：导航项映射（200 宽/项 180×32/间距 0/首项 y=50/搜索 180×30/选中 `#50C8C8C8`/悬停 `#28C8C8C8`/指示条 3×20）。
- **通知**：锚定触发控件（gap 8、最大宽 300、2000ms、展开 180ms/关闭 120ms/上滑 12、ESC）；
  无锚点默认右上角标题栏下 y=42；内部事件不进入通知。
- **模态**：460 内容宽、28 padding、`#2C2C2C`/`#464646`/圆角 8、按钮 100×32/间距 8、遮罩 Black α180；
  确认/错误共用；错误标题逐字「恢复失败」。
- **起始页**：三列左=链接与文档、中=版本与 ffmpeg、右=变更日志与提示；长路径换行不遮挡相邻列。
- **关于/致谢页**：结构完整（致谢名单数据为占位演示）。
- **已知差异**：产品名 FreeFUI、GPU 共享显存无数据、RAM 口径近似、多显示器居中仅单屏验证、
  零散通知调用点未全部锚定、标题栏边框/阴影未自绘。

## 10. 参数面板/页面布局验收（v0.4.2）

### 10.1 U3 参数面板骨架

```bash
scripts/cargo.sh test -p freefui-ui --lib          # 参数面板页面/弹窗渲染与常量测试
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/param-overview.png --page preset-panel/overview
```

验收项（值以当前代码为准；`alignment-report.md` §4.1 有逐项对照）：
- 15 子页统一 **平铺骨架**：无自造 `page_header`/`widgets::card`；`param_page_title`/`param_group_title`
  （13pt Silver）/`labeled_row`（42 高、标签列 200）/`param_checkbox`（22×22、圆角 3、选中强调色+白勾）。
- 二级导航 210、项高 32、item_spacing.y=0（20 项约 600 高）；总内边距 **20**（页框架 0 + 页面 20）。
- 13 个滤镜弹窗按 Designer ClientSize 建尺寸表，`min_size = 90% 默认`：扫描 584×116、翻转 384×241、
  抽帧 984×561、烧录字幕 1184×611、画面区域 772×588、超分 684×561、插帧简易 634×511 等。

### 10.2 U4 页面布局

```bash
scripts/cargo.sh test -p freefui-ui --lib
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/page-queue.png --page queue
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/settings-interface.png --page settings/interface
```

验收项（值以当前代码为准；`alignment-report.md` §4.2–§4.5）：
- **分页 padding**：起始 15、队列 0、参数面板 0（页内再 20）、其余 20。
- **设置**：导航 3 说明+2 分隔+12 页（v0.4.2 当时；v0.6.2 起为 5 页，关于只保留主导航；v0.6.4 起为 4 页），平铺分组、行高 42/标签 200。
- **队列**：55 高工具条+60×35 按钮+8 列 Designer 列宽；表格 40/40；日志窗 **634×461**；
  查看参数 **742×537** 双栏 370+372。
- **集成工具**：容器 **848×579**、导航 6 个工具页 + 2 个分隔（无占位项）、标题「抽流（取出纯流）」「质量评测」
  「Whisper 字幕生成」；质量图表 **960×560**（最小 720×420）。
- **其他页面**：准备工具条 857×40/按钮 100·130·170/排序 207/列 300·auto；媒体信息 883 限宽+563 原始区；
  性能监控 913×632 三列（内存列溢出已修）；播放器 849×638 限宽；起始页三列与关于/致谢页结构。
- **残余白名单**：设置/工具控件未逐项按 Designer 顺序/宽度重排；可编辑下拉 ComboBox 近似；
  表格/多行框逐控件高度待截图基线；视频帧预览映射保持；弹窗按钮位置逐弹窗微调；白名单页导航保留+说明。

## 11. 主题/视觉 token 验收（v0.4.3）

```bash
scripts/cargo.sh test -p freefui-ui --lib          # theme/Palette/ThemeMode 单测
# 浅色：独立 data 目录 Settings.json 写 {"version":1,"ui":{"theme":"light","scale":1.0,"language":"zh-CN"}}
FREEFUI_DATA_DIR=artifacts/u6-data/light FREEFUI_BACKEND=x11 \
  scripts/screenshot.sh docs/screenshots/theme-light-start.png --page start
```

验收项：
- `theme.rs` **Palette 化 178 色槽**（169 文档 token + 9 修复 token，139 引用）；显式 `DARK`/`LIGHT`，不运行时转浅。
- **ThemeMode**：Dark / System / Light；支持主题模式导入（跟随系统/浅色/深色，默认深色）；System 用 egui
  `raw.system_theme` 回退 Dark。
- C6：文本选中深浅、Tooltip 300×350+pad10+radius0+delay0.25、窗口边框 `#3C3C3C`/`#282828`、危险色；
  控件级 token（下拉/Tab/表格/滚动条/滑条/复选 16–32/开关/通知/模态 α48/图表 8 色/日志 13 色/queue_status 6）；
  19 处 raw ComboBox token 化；浅色 link/chip/switch/gauge 对比修正。
- 主题 token 清单 `theme-tokens.json`（247 token）；内部研究文档仅维护者参考。

## 12. 覆盖率 / DPI / 窄窗 / 截图验收（v0.4.3）

```bash
# 覆盖率（由内部研究脚本生成覆盖率报告；仅维护者参考）
python3 tools/extract_designer_layout.py --no-write --stats   # U1 清单基线
# DPI 1.0/1.25/1.5：独立 data 目录 Settings.json 写 ui.scale 后重拍（详见 内部验证记录 §1.1）
FREEFUI_DATA_DIR=artifacts/u6-data/scale125 FREEFUI_BACKEND=x11 FREEFUI_SCREENSHOT_SIZE=1600x1000 \
  scripts/screenshot.sh artifacts/screenshots/u6-scale125-queue.png --page queue
# 窄窗：请求 1184×661（逻辑尺寸；PNG 物理 = 逻辑×1.5）
FREEFUI_SCREENSHOT_SIZE=1184x661 scripts/screenshot.sh artifacts/screenshots/u6-narrow-start.png --page start
```

验收项与证据（`内部验证记录`、覆盖率报告（内部））：
- 覆盖率：Form **✅24 / 🟡35 / ⬜2 / ⚪12**；控件强匹配 **508/728=69.8%**、存在性 **90.0%**；
  Items 77.7%、WaterText 82.7%。
- **DPI 1.0/1.25/1.5 修复后 18/18 通过**；**窄窗 1184×661 5/5**；**1000×640 被 `MIN_INNER_SIZE` 钳制**
  （白名单；`FREEFUI_SCREENSHOT_SIZE` 为逻辑尺寸）；**浅色 6/6**；**深色回归 6/6**。
- 白名单 **W-01..W-05**（窗口装饰 / DPI-zoom 映射 / 字体度量 / egui 流式布局 vs 绝对坐标 / 合成器与内置选择器），
  FEATURE-MATRIX「已知差异」按此记录并区分「平台必需」与「暂未对齐」。
- 残余：队列 150% 压缩列、chip error 4.19:1、弹层/Window 共用 `window_stroke`、150%+浅色未组合截图、
  Wayland 原生未实测、深色 hover 200ms 等有意 token 变化、覆盖率缺口归 v0.4.4。

## 13. v0.4.4 质量评测/小修/残余验收

### 13.1 自动化

```bash
scripts/test.sh                      # fmt + clippy + 全 workspace（890/0/3）
scripts/e2e.sh                       # 7 段全绿
scripts/cargo.sh test -p freefui-core --test queue_integration -- --ignored
scripts/cargo.sh test -p freefui-ui --lib          # 弹窗滑块/监控下拉/媒体输出等 UI 测试
```

### 13.2 C4 VMAF 运行时模型（手动 + 自动化）

- 逐模型验证：合成 **192×192 灰帧** + `libvmaf`；每个模型 **10s 超时**；取消时杀进程组；
  检查中禁用入口；HDR **8 项**目录常显 + 可用性提示；查询失败提示；结果按原名 + `hdr_` 标记追加到检查入口后。
- 模型列表精简：排除非 NEG V0、HDR 目录、CUDA/4K/HFR 排序；**手动**逐个模型跑一次（无 GPU 环境用 CPU/libvmaf）。
- 自动化：`crates/ui/src/pages/tools/quality.rs` 相关单测；真实 ffmpeg 门控测试
  `FREEFUI_TEST_VMAF_FFMPEG=1`（本机如可用）。

### 13.3 C7 + U6 残余

- 候选去重大小写不敏感；总览滚动 offset 回归测试；原子写审计：四处 `tmp+fsync+rename`（未抽公共 helper，
  已记录于审计/报告）；U6 覆盖率缺口见 覆盖率报告（内部）（媒体流选择器归 C5）。

### 13.4 设置/起始/媒体/监控/弹窗（手动为主）

- 设置-功能设定 4 项：系统状态（未实现=白名单）、自动重置/独立参数面板（保留占位设置）、任务名称混淆
  （仅接线引擎）；性能调度：自动开始数量 10 档、处理器核心 taskset（仅入队工具混流/合并/Whisper 生效）、
  100×32 快速填写框；D-22 关闭文案（确认后 Detach 不杀任务、重启恢复断开）。
- 起始页 15 项（左 9 链接/中 5 更新+3F 产品/清理内存；新闻/更新 `[无网络]` 占位）。
- 媒体信息：整宽说明按钮 + **843×563** 单块输出框（可选文本/Ctrl+C），ffprobe JSON 调用保留。
- 4 滤镜弹窗（deband/denoise/sharpen/grain）滑块：范围/步长/默认/精度按设计规格，方式切换重置+seed 默认、
  越界 clamp、保留精度。
- 性能监控 CPU 组/显卡/数据源 3 下拉：真实枚举、无 GPU WaterText、LHM 白名单。
- 截图：41 页深色矩阵重拍 + 6 张浅色不变；手动检查 `page-start`/`page-monitor`/`page-tools`/`param-*` 等。

### 13.5 残余白名单（据实）

系统状态未实现；自动重置/独立参数面板为保留占位设置；工具亲和性仅入队工具生效；起始页更新/新闻不联网；
媒体输出 JSON vs `-HIMA` 纯文本差异；无 GPU 共享显存段；LHM 未实现；非默认卡 `nvidia-smi` UI 线程节流；
deband libplacebo float 参数 UI 精度有限；U6 覆盖率缺口见 coverage-report（媒体流选择器=C5）。

## 14. 媒体流选择器验收（v0.5.0）

### 14.1 自动化

```bash
scripts/test.sh
scripts/cargo.sh test -p freefui-core probe::streams      # ffprobe 文本解析/列表文本/0:v? 全选/0:v:i 写回
scripts/cargo.sh test -p freefui-app stream_probe          # StreamProbeState 超时/取消/关窗
scripts/cargo.sh test -p freefui-ui stream_selector        # 模态布局/分组/按钮/写回
```

### 14.2 手动验证（无头 + 截图）

```bash
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/stream-selector.png --page preset-panel/stream-selector
# 真实多轨样本（若本机有）：流控制页「可视化流选择器」→ 打开文件 → 勾选视频/音频/字幕 → 确认
# 取消/超时：探测中按 Esc/X/关窗应 SIGKILL 进程组并可重新打开
```

验收项（值以当前代码为准）：
- 模态 **665×462**、列表 **641×378**、分组色 CornflowerBlue/MediumPurple/OliveDrab、title 副行；
- 全选视频/音频/字幕 **100×30**；打开文件/重置选择 **100×30**；确认选择 **120×30** 右对齐；拖放；
- Esc/X 取消；双击行切换；loading/失败/超时/空输出统一 IndianRed 提示；无初始文件（入口传当前三字段文本+索引 `"0"`）；
- 写回 `stream_*_map`（Vec 每项 `0:v:i`，join 后与设计规格单字符串一致）；流控制页按钮 **200×32** 接通；
- 截图 page id `preset-panel/stream-selector`（当前矩阵 40 页）。
- **白名单**：完整键盘勾选/导航与整行选中态未实现；真实多轨样本缺失（demo+假 ffprobe 覆盖）。

## 15. v0.6.0 界面整理验收

### 15.1 页面与导航

```bash
scripts/cargo.sh test -p freefui-ui --lib
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v060-settings.png --page settings/interface
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v060-about.png --page about
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v060-start.png --page start
```

验收项：
- **二级导航贴边布局**：集成工具/软件设置二级导航与参数面板一致（页框架 padding 0，内容区 20px）。
- **设置导航 6 页**（v0.6.0 时；v0.6.2 起为 5 页；v0.6.4 起删除转译辅助页，现为 4 页）：界面显示/性能调度/功能设定/转译辅助/高级/关于；白名单占位页已删除。
- **主题三项**：仅「跟随系统 / 浅色模式 / 深色模式」（默认深色，无括号说明）。
- **关于页**：项目信息（版本/MIT/第三方依赖/字体/外部 FFmpeg/快捷键/数据目录）；v0.6.3 起说明跨平台重实现定位（非官方、非原作者）。
- **起始页**：文档与资源（FFmpeg 官方文档/滤镜文档/egui 项目主页）、版本与 ffmpeg、变更日志（v0.1–v0.6），
  无外部项目链接/更新/系列产品/水印。
- **GPU 数据来源**：监控页文案「内置监控」。

### 15.2 核心与 CLI

```bash
./target/release/freefui --help
scripts/cargo.sh test -p freefui-core --lib      # 自动命名/预设旧键导入兼容
scripts/cargo.sh test -p freefui-app --lib        # CLI 参数解析/日志前缀/passlog 命名
```

验收项：
- **自动命名后缀** `_compat`（枚举 `AppendCompat`；预设 JSON 键「附加_兼容后缀」+旧键导入兼容）。
- **日志前缀** `[FreeFUI]`；**passlog** `freefui-passlog-*`；`PRODUCT_SUBTITLE` 改为中性的产品形态描述。
- **CLI 新参数** `--preset-file/--in-point/--out-point`；旧别名保持隐藏兼容（`--help` 不展示）。
- **截图矩阵**：42 页深色矩阵 + 6 张浅色截图全部按 v0.6.0 重拍；页面 id 清单不变。

### 15.3 v0.6.1 小修验收

- **集成工具导航**：二级导航为 6 个工具页 + 2 个分隔，确认已无占位项。
- **背景行为**：深色模式为纯色背景（截图确认无背景图），浅色模式仍显示背景图；背景绘制有主题判定与相关测试。
- **质量评测布局**：「刷新/取消」按钮与「选择 VMAF 模型」控件垂直对齐（空出标签行高度，与下拉同一水平线）。
- **截图矩阵**：42 页不变（v0.6.4 清理后为 40 页）；起始页/工具页已按变化重拍；浅色 6 图重拍。

### 15.4 v0.6.2 验收

**VMAF AUTO 行 UI**：
```bash
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v062-vmaf-auto.png --page tools/quality
scripts/cargo.sh test -p freefui-ui --lib      # model_row_label 单测
```
- AUTO 行只显示「AUTO」，不再显示占位模型名/版本胶囊；`model_row_label` 有单测；自动选型逻辑（V1/HDR、
  V0 NEG 回退、结果注明）不变。

**设置「关于」去重**：
- 软件设置二级导航为 **4 页**（界面显示/性能调度/功能设定/高级；v0.6.2 时含转译辅助为 5 页，v0.6.4 起删除），无「关于」页；关于信息只在主导航
  「关于」页一处。

**Intel GPU 监控（手动）**：
```bash
# 有 Intel 显卡的机器：打开性能监控页，确认「内置监控」来源与 Intel 名称/利用率表盘/共享+专用显存
ls /sys/class/drm/card*/device/vendor        # 0x8086
```
- 检测 `/sys/class/drm` vendor 0x8086、pci.ids 取名（回退「Intel 显卡（驱动）」）、同 PCI 去重、render 优先；
  rc6 差分估算利用率（首次 0、0–100、无数据降级「不可用」）；i915 dGPU 专用显存 sysfs；共享内存 fdinfo
  `drm-memory-*` 聚合（失败静默 0）；温度功耗可选；GPU 数据来源下拉与默认卡匹配支持 Intel；tooltip 三厂商。
- 本机 Meteor Lake-P 实测可检测、连续采样 0.0%→97.5%；xe 路径/i915 dGPU/真实 fdinfo 客户端/hwmon 未全实机确认。

**矩阵**：40 页深色（v0.6.3 时 42 页；v0.6.4 删除转译辅助页并清理 settings/about 后 40）+ 6 张浅色截图。

## 16. v0.6.3 项目定位修正 + 通知排版验收

### 16.1 通知浮层排版（截图 + 单测）

```bash
scripts/cargo.sh test -p freefui-ui notification
FREEFUI_BACKEND=x11 FREEFUI_OVERLAY_ONLY_NOTIFICATIONS=1 \
  scripts/screenshot.sh artifacts/screenshots/v063-notification.png --page widgets-demo-overlay
FREEFUI_BACKEND=x11 FREEFUI_OVERLAY_ONLY_NOTIFICATIONS=1 FREEFUI_OVERLAY_LONG_NOTIFICATION=1 \
  scripts/screenshot.sh artifacts/screenshots/v063-notification-long.png --page widgets-demo-overlay
```

验收项：
- **图标可见**：四个等级的图标（`i` / `√` / `!` / `×`）在捆绑字体中均有字形（`uv_rect` 非 0）；
- **左边界一致**：不同等级通知的正文左边界相同（固定图标列 16 + 间距 8），卡片左右留白对称；
- **基线对齐**：图标与正文首行基线对齐；单行正文在卡片内垂直居中；
- **高度精确**：卡片高度 = 上下内边距 + 内容高度；无锚点叠放起点 = 标题栏下 42、间距 8、右边距 16；
- **回归测试**：`notification_level_icons_are_visible_in_bundled_font`、
  `notification_layout_aligns_icon_and_body_columns`、`notification_cards_render_with_exact_layout_size`。

### 16.2 项目定位文案（文档/关于页/起始页）

```bash
scripts/cargo.sh test -p freefui-ui about start
scripts/cargo.sh test -p freefui-core product_identity
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v063-about.png --page about
DISPLAY=:0 scripts/screenshot.sh artifacts/screenshots/v063-start.png --page start
```

验收项：
- **README / LICENSE / THIRD-PARTY-NOTICES**：均说明“FFmpegFreeUI（3FUI）跨平台重实现、非官方/非原作者、
  参考公开源码与行为、不直接使用原项目代码与 UI 架构（LakeUI）”；
- **关于页**：标题副行为跨平台重实现定位，许可区含“参考项目 FFmpegFreeUI（MIT，© 1059 Studio）”；
- **起始页**：变更日志含 v0.6.3 条目；不冒充官方/原作者，不含支持者名单等无关内容。

### 16.3 v0.6.4 删除转译辅助 + 缺字形修复验收

```bash
scripts/cargo.sh test --workspace
FREEFUI_BACKEND=x11 FREEFUI_OVERLAY_ONLY_NOTIFICATIONS=1 \
  scripts/screenshot.sh artifacts/screenshots/v064-widgets.png --page widgets-demo
```

验收项：
- **设置导航 4 页**：界面显示/性能调度/功能设定/高级；`settings/transcode` 页面 id 不再可路由（旧 URL 回退）；
  `settings-transcode.png` 已删除；失效的 `settings/about` 路由与 `settings-about.png` 已清理，截图矩阵 40 页。
- **旧设置兼容**：含 `behavior.override_args_transfer` 的旧 `Settings.json` 可正常加载（未知键忽略），其它配置不丢，
  重存不再写出该键；单测 `legacy_override_args_transfer_key_is_tolerated_but_ignored`。
- **缺字形修复**：滤镜自定义列表删除按钮为 `×`（可见）；排序页提示文案 `× 删除`；`grep -rn "✕" crates/ui/src` 仅剩注释/测试说明。
- **全量回归**：test **935 passed / 0 failed / 4 ignored**、fmt/clippy 0、e2e 7 段、release/self-test、40 页矩阵 + 6 浅色。

### 16.5 v0.6.6 跟进上游 FFmpegFreeUI 6.6.6 验收

```bash
scripts/cargo.sh test --workspace
scripts/cargo.sh test -p freefui-core tools::quality     # VMAF 对齐/失败隔离/取段/4K 阈值
FREEFUI_TEST_REAL_FFMPEG=1 scripts/cargo.sh test -p freefui-core --test tools_real   # 真实 ffmpeg 门控
scripts/cargo.sh test -p freefui-ui                       # 质量评测 UI/错误引导/日志窗口
FREEFUI_BACKEND=x11 scripts/screenshot.sh artifacts/screenshots/v066-quality.png --page tools/quality
```
验收项：
- **VMAF 对齐**：等比缩放+居中补黑到同一画布，奇数边/不满足 4 倍数回退 `yuv444p16le/12le/10le/444p`；分数与帧数变化已验证。
- **失败隔离**：非 HDR 源+HDR 模型显示「非HDR」；AUTO/模型准备失败只废 VMAF，PSNR/SSIM/XPSNR 继续；取消仍结束整批。
- **精准取段**：起点>0 时输入侧 `-ss` + `-copyts -start_at_zero` + `trim=start_pts`（微秒），长视频晚起点加速且帧准确。
- **Auto 4K**：`max(w,h)>2560 || min(w,h)>1440` 选 4K 模型；边界单测（2560×1440 不选）。
- **编码器库**：视频 74 / 音频 39 / 分类 30；旧预设 `lossless`/`profile high` 可加载/导出不丢数据。
- **队列日志**：进度独立上限 0/100/200/300、默认关闭；「进度日志」模式；普通行 16 KiB/进度行 256 字符截断。
- **错误引导**：队列失败/ffmpeg 缺失引导弹窗 + 今日/本月/永久免打扰；旧 Settings 无新字段可加载。
- **全量回归**：test **1038 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、release/self-test、40 页矩阵 + 6 浅色。

### 16.4 v0.6.5 跟进上游 FFmpegFreeUI 6.6.0 验收

```bash
scripts/cargo.sh test --workspace
# 队列持久化：坏主文件归档/回退、NUL 容错、重复 ID、主备双写
scripts/cargo.sh test -p freefui-core queue::persistence
# 批量定位（真机可选，环境无桌面时走回退）
scripts/cargo.sh test -p freefui-platform paths
FREEFUI_BACKEND=x11 scripts/screenshot.sh artifacts/screenshots/v065-queue.png --page queue
```

验收项：
- **持久化**：坏主文件→`.corrupt-*` 归档+可重建；主坏备好→静默恢复；NUL/BOM 边界容错；重复 TaskId 拒绝；
  主+备都坏且无法归档→暂停保存、原文件保留、退出保存失败可取消（app 测试覆盖）。
- **调度语义**：已停止任务不自动启动；重置受全局自动开始约束；等待停止清理确定性续调度（core 回归用例）。
- **不再提示**：通知卡片按钮→抑制 key 持久化；旧 Settings 兼容；抑制后不再入队（core/ui/app 单测）。
- **队列交互**：多选定位分类/异步/失败明细；复制命令行单换行+计数；右键未选中先选中（ui 单测）。
- **全量回归**：test **970 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、release/self-test、40 页矩阵 + 6 浅色。

### 16.13 v0.7.2：查看参数窗标题栏覆盖修复

- 根因：双栏之间同时使用显式 `add_space(8)` 与水平布局 `item_spacing=8`，列宽合计超出内容区 8px，
  固定 742 宽窗口被撑宽，egui 标题栏布局矩形未能覆盖新增宽度。
- 修复：移除显式列间距（保留 item_spacing）；`ParamsWindowOutcome.window_rect` + 测试断言窗口宽度保持 742±1，
  旧代码下该断言会失败（实测 750）。

### 16.12 v0.7.1：日志视图 / 二级窗口 / 布局回归工具

```bash
./scripts/layout-regression.sh                      # B1：150 次渲染矩阵
scripts/cargo.sh test -p freefui-ui layout_probe    # B1：越界断言 + 敏感度
scripts/cargo.sh test -p freefui-ui queue_log       # B2：虚拟化/选择/冻结/性能
scripts/cargo.sh test -p freefui-ui widgets::tests::secondary_window  # B3：入场动画
scripts/cargo.sh test --workspace
```

验收项：
- **B1**：15 个参数页 × 5 窗口（1184×661…1920×1080）× 缩放 1.0/1.25，断言参数控件不越水平视口；
  预设管理行 B、音频质量行、质量参数行回归；敏感度用例证明越界会失败。仅 `cfg(test)`。
- **B2**：日志默认虚拟化（5 万行只布局可见行；实测 3 帧 ~8ms）；「选择文本」跨行选择 + Ctrl+C；
  选择模式冻结快照，追加日志不丢选区；`AlwaysVisible` 滚动条固定宽度，50k 冻结帧 2–4 帧 <300ms；
  退出后刷新到最新；空日志/长行/多 Tab/主题/滚动回归。
- **B3**：二级窗口统一 Frame/标题/尺寸 + 0.15s 淡入 8px 滑入；`animations=false` 立即完成；
  迁移日志/查看参数/13 滤镜/教程/质量图表/基准确认；关闭重开重播。
- **附加**：`docs/TESTING.md` §19 记录 B1 未覆盖项（自定义参数子页、非参数页、弹窗展开态、浅色主题）。
- **全量回归**：1175 passed / 0 failed / 6 ignored、fmt/clippy 0、e2e 7 段、release/self-test。

### 16.11 v0.7.0：上游 6.6.8 对齐（基准测试 / 预设保存 / 音频色彩 / UI）

```bash
scripts/cargo.sh test -p freefui-core benchmark
scripts/cargo.sh test -p freefui-core preset::io
scripts/cargo.sh test -p freefui-ui benchmark
scripts/cargo.sh test -p freefui-ui pages::preset_panel
scripts/cargo.sh test --workspace
```

验收项：
- **基准测试**：命令快照（testsrc2、`-f null -`、`-an`、`-progress pipe:1`、保留 `-init_hw_device`/`-filter_hw_device`、
  copy/disabled 报错）；runner 取消/首帧 15s 超时/退出码/stderr 尾部；UI 卡片、确认框、八档评价。
- **预设管理**：`save_new` 重名 `-2/-3…` 避让、排他写绝不覆盖、空名时间戳、导入避让；覆盖仅用户预设+二次确认；
  默认来源「用户自定义」；拖拽排序写 `.preset-order.txt`。
- **音频/色彩**：仅用户编辑时双向互斥；加载旧预设保留双值；色彩 gating 只禁用不清空，附原因提示。
- **数据与文案**：GIF `-loop`（默认 0、范围 -1..65535）；libaom 中性描述；常驻标签/中性 tooltip；
  `ⓘ` painter 图标；媒体信息页单滚动。
- **已知边界**：C05 Windows 逐进程 GPU 仅交叉编译 + 单测，运行时未验证。
- **全量回归**：1139 passed / 0 failed / 6 ignored、fmt/clippy 0、e2e 7 段、release/self-test。

### 16.10 v0.6.12：ffmpeg 路径热重载 / Intel 监控引擎口径

```bash
scripts/cargo.sh test -p freefui-core --lib reload_settings_updates_planner_programs_for_later_spawns
scripts/cargo.sh test -p freefui-platform --lib engine_adapter::tests::planner_hot_reloads_program_paths
scripts/cargo.sh test -p freefui-platform --lib monitor::tests::fdinfo_engine_busy
scripts/cargo.sh test -p freefui-ui --lib pages::monitor
```

验收项：
- **路径热重载**：`PlanProvider::update_programs` 默认 no-op；引擎 `ReloadSettings` 把当前 ffmpeg/ffprobe 同步给计划端口；
  platform `CorePlanProvider` 的 `RwLock` 路径在下一次 `plan()`/`probe_duration()` 生效（回归测试断言 spawn 程序为新路径）。
- **错误口径**：`no decoder found for: hevc` 单独提示缺少解码器（Fedora ffmpeg-free 等），不再触发硬件驱动建议；
  只有 `failed to create a vaapi device` 等具体初始化错误才提示 GPU/`/dev/dri`。
- **诊断日志**：启动打印实际 ffmpeg/ffprobe；任务日志与实际 spawn 路径不一致时补「实际程序」；任务失败把最近 40 行写 stderr。
- **Intel 引擎口径**：`video`（VCS）映射为 VideoDecode（UI 标「视频编解码」，含编码+解码）、`video-enhance` 映射为
  新增 `VideoEnhance`（「视频增强」）；只有显式 `drm-engine-video-encode` 才显示独立编码。Windows PDH 口径不变。
- **全量回归**：1073 passed / 0 failed / 6 ignored、fmt/clippy 0、e2e 7 段、release/self-test。

### 16.9 v0.6.11：错误弹窗闪烁 / 参数总览高度 / 身份信息

- 错误提示浮层连续显示时入场进度不回退（`widgets::tests::overlay_entrance_stays_visible_while_called_every_frame`）。
- 参数总览双栏 `set_min_height(可用高度)`，左右各自滚动；1200×800 下左侧内容完整可见（截图 `param-overview.png`）。
- 硬件失败引导：`queue_task_failed_with_log` 对 VAAPI/QSV/no decoder 日志追加驱动/`/dev/dri`/软件编码器提示。
- 关于页开发者/项目主页、Cargo authors、LICENSE 版权 = NagatoAsa；git 提交身份同名同邮箱。

### 16.8 v0.6.10：Linux 原生 GPU provider 验收

```bash
cargo test -p freefui-platform gpu::linux
cargo test -p freefui-platform --test linux_gpu_native
cargo test -p freefui-ui pages::monitor
# 真实运行：打开性能监控页，观察 GPU 适配器/表盘/状态卡；外部观察 ps 无 nvidia-smi
```

验收项：
- **适配器枚举**：`/sys/class/drm/card*` 的 vendor/device/PCI BDF/名称；同 PCI 多 cardN 去重；虚拟 DRM 驱动过滤；
  无 DRM/容器返回空并降级。
- **NVIDIA**：NVML `.so` 动态加载（无驱动安全 `None`；坏路径 `FREEFUI_NVML_PATH` 不 panic）；利用率/显存/温度/功耗；
  PCI busId 对齐；无逐引擎数据时 UI 自动隐藏。
- **AMD**：`gpu_busy_percent`/`mem_info_vram_*`/hwmon；仅 3D 引擎；缺字段为 `Unsupported`。
- **Intel**：i915/xe rc6 + fdinfo `drm-engine-*` 差分；共享/专用显存；无硬件/权限安全降级。
- **架构**：Linux 产品路径不 spawn `nvidia-smi`（集成测试用假 `nvidia-smi` 标记 + `ps` 0 命中验证）；
  UI 从 `SystemSample.gpus/gpu_engines` 读取，UI 线程不再按需采样。
- **全量回归**：1067 passed / 0 failed / 6 ignored、fmt/clippy 0、e2e 7 段、release/self-test。

### 16.7 v0.6.8 journal / 多任务 Tab / 硬解回退验收

```bash
scripts/test.sh                 # 1038 passed / 0 failed / 6 ignored
scripts/e2e.sh                  # 7 段全绿（含队列保存/恢复路径）
cargo test -p freefui-core queue::            # journal 增量/压缩/旧格式/尾截断/主备择新
cargo test -p freefui-ui queue_log::          # 多任务 Tab 状态机
cargo test -p freefui-core tools::quality     # 硬解 argv + 软件 fallback planner
cargo test -p freefui-app tool_host           # 硬解失败→回退执行器
```

验收项：
- **R8**：增量保存/4 MiB 压缩/旧全量 JSON 兼容重建/主备择新/尾记录截断忽略/坏文件归档/空队列删除双文件。
- **R9**：多 Tab 新增/激活/去重/关闭相邻/关最后关窗；每 Tab 独立缓存与显示模式；demo `--page queue-log` 正常。
- **R10**：普通指标两路 `-hwaccel auto` 且回退 `-hwaccel none`；CUDA VMAF 失败回退软件 `libvmaf`；
  CUDA 输入 `yuv444p16le`；回退成功按 fallback 结果计分。
- **S1–S3**：主题动画开关关闭时瞬时；截图模式强制关闭动画；spinner 33ms 重绘节流。
- **全量回归**：1038 passed / 0 failed / 6 ignored、fmt/clippy 0、e2e 7 段、release/self-test、40 页矩阵 + 6 浅色。

### 16.6 v0.6.7 Windows 支持与跨平台构建验收

```bash
# Linux 原生（发布机）
scripts/test.sh
scripts/e2e.sh

# 交叉编译检查（Windows x64/ARM64、Linux ARM64）——需安装对应 target
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc aarch64-unknown-linux-gnu
cargo check --workspace --target x86_64-pc-windows-msvc
cargo check --workspace --target aarch64-pc-windows-msvc
cargo check --workspace --target aarch64-unknown-linux-gnu

# Windows 原生（GitHub Actions windows-latest 或本机）
cargo build --release -p freefui-app
./target/release/freefui --version
```

验收项：
- **Windows 进程控制**：Job Object 终止整棵进程树；ntdll 暂停/恢复；后台进程不弹控制台；`explorer` 目录定位。
- **平台编译**：Linux x64/arm64、Windows x64/arm64、macOS arm64/x64 均 `cargo check`/release 构建通过；
  单实例在 Windows 允许多开（不再阻塞启动）。
- **发布产物**：6 个平台压缩包 + `.sha256`；macOS 未签名说明；Linux ARM64 交叉产物不本地运行冒烟。
- **全量回归**：test **1004 passed / 0 failed / 6 ignored**、fmt/clippy 0、e2e 7 段、release/self-test、40 页矩阵 + 6 浅色。

## 17. 测试约定

- 单元测试放在模块内 `#[cfg(test)] mod tests`；跨模块测试放 `crates/<crate>/tests/<topic>.rs`。
- core 逻辑 TDD；命令生成使用黄金快照（`crates/core/tests/golden/*.txt`）。
- 真实 ffmpeg 相关测试必须环境变量门控（默认不跑），CI/普通 `cargo test` 不依赖外部程序。
- 所有测试必须可在无网络、无 gcc、home 只读的环境下通过（依赖已预取/缓存）。
- 纯文档改动无需跑真实 ffmpeg 用例与全量代码门槛，至少检查 Markdown 相对链接与格式；
  若同时修改脚本/配置/源码，再执行对应的 fmt/clippy/test/e2e 等适用门槛。

## 18. 调试/截图钩子（仅用于自动化验证，正常运行不触发）

| 环境变量 | 作用 |
| --- | --- |
| `FREEFUI_PICKER_DEMO=1` | 启动即打开**内置**文件选择器（降级实现；`FREEFUI_PICKER_DEMO_DIR` 覆盖起始目录） |
| `FREEFUI_INTERNAL_PICKER=1` | 强制使用内置文件选择器（无 XDG Portal 的桌面/自动化环境） |
| `FREEFUI_NATIVE_PICKER_DEMO=1` | 启动即打开**系统原生**文件选择器（用于桌面截图验收） |
| `FREEFUI_PREPARE_QUEUE_DEMO=1` | 注入演示媒体并执行一次「加入编码队列」，验证 准备文件 → 队列引擎 链路（`FREEFUI_PREPARE_QUEUE_DEMO_DIR` 指定媒体目录） |
| `FREEFUI_WINDOW_CHROME=auto\|custom\|system` | 覆盖窗口边框策略（默认自绘标题栏；系统标题栏为可选） |
| `FREEFUI_BACKEND=auto\|wayland\|x11` | 覆盖 Linux 窗口后端；X11/XWayland 支持文件拖拽（Wayland 原生不支持） |
| `FREEFUI_DIALOG_DEMO=<kind>` | 打开指定滤镜弹窗（抽帧/插帧/超分等，用于弹窗截图） |
| `FREEFUI_PROBE_FILE=<路径>` | 媒体信息页启动即加载指定文件 |

示例：

```bash
FREEFUI_PREPARE_QUEUE_DEMO=1 FREEFUI_PREPARE_QUEUE_DEMO_DIR=artifacts/demo-media \
  DISPLAY=:0 ./target/debug/freefui --screenshot docs/screenshots/queue-after-add.png --page prepare
```

## 19. 布局越界自动回归（B1）

把「窄窗/高缩放参数控件被挤出水平视口」（如 t6 F1 预设行按钮、F3 音频行裁切）从人工看截图
变成 headless 断言；不依赖显示器/GPU/真实 ffmpeg。

```bash
scripts/layout-regression.sh
# 等价的单项命令：
scripts/cargo.sh test -p freefui-ui --lib layout_probe -- --nocapture
```

机制（`crates/ui/src/layout_probe.rs`，仅 `#[cfg(test)]` 引入）：

- 线程局部记录器：测试内启用后，`widgets` 的 `text_field` / `editable_combo` /
  `secondary_button` / `labeled_row` 记录自身 rect 与当时的水平视口（`Ui::clip_rect()`）；
  未启用时不产生记录，不影响其他测试。表格行内控件不记录（避免横向滚动误报）。
- 逐页 harness：`AppState` + 临时 `DataPaths`，复刻 app 外壳几何（标题栏 42 + 一级导航 200），
  渲染 15 个参数面板子页（含预设管理）。
- 断言：控件 rect 不超出水平视口；垂直越界允许（参数页纵向滚动是正常行为）。
  失败信息包含页面 / 窗口尺寸 / 缩放 / 控件标识 / rect / 视口。

矩阵与被覆盖页：

| 维度 | 取值 |
| --- | --- |
| 窗口（逻辑点） | 1184×661、1280×800、1280×960、1440×900、1920×1080 |
| `ui.scale` | 1.0、1.25 |
| 参数页 | 15 个子页全部渲染；除「自定义参数」默认说明子页外，每页至少断言一个已记录控件 |

命名回归：预设管理行 B（覆盖保存当前 / 名称框 / 变更名称）@1184×661；音频质量两行
@1184×661、1280×960；视频质量参数行 @1184×661（均含缩放 1.0/1.25）。

敏感度证明（测试内置，不需要手改代码）：`probe_flags_controls_pushed_out_of_narrow_viewport`
在 160px 视口里放 6 个不换行按钮，断言记录器报越界且报告含页面/rect/视口；
`probe_reports_real_page_overflow_below_min_window_width` 把质量页放进低于 `MIN_INNER_SIZE`
的 800×661 视口，断言真实页面/harness 同样能报越界。

未覆盖项：`custom-args` 默认「自定义参数说明」子页只有说明文本（无探针控件类型），
其余 3 个子页切换状态是页面私有 egui 临时数据，harness 无法注入，故该页只渲染不产生控件断言；
弹窗/下拉展开态、字体族差异、浅色主题不在本探针矩阵内（截图验收仍负责这些）。
