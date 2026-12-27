# ffmpegfreeui-rs

简体中文、跨平台的 **FFmpeg 图形界面**，使用 Rust + egui 编写。它把「加入文件 → 调整参数 → 存取预设 →
加入编码队列 → 编码与监控」串成一条完整工作流，让日常转码与压制不必再记忆命令行参数。

本项目是 FFmpegFreeUI（3FUI）的独立跨平台重实现，由第三方开发者维护，**非原作者、非官方项目**。

[![Release](https://img.shields.io/github/v/release/NagatoAsa/ffmpegfreeui-rs)](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

## 功能概览

| 模块 | 能力 |
| --- | --- |
| 核心转码 | 支持普通编码、按时间区间编码与两遍编码；分段编码与断点续编（标准单次、恒定帧率，带分段校验、已校验段复用与合并）；自动命名与输出冲突检测，启动前拒绝输出与输入相同并保证同输出互斥。 |
| 参数面板 | 输出、解码、编码器、画面、质量、色彩、音频、剪辑与滤镜等分组；常用滤镜弹窗；参数总览实时联动，按视频/音频/其它类别着色并醒目显示警告行；命令行模板与查看参数支持语法高亮（超长文本跳过着色）；标题与复制按钮独立于文本表面、行号槽固定贴左，自定义参数说明与章节教程支持 Markdown 行内代码、代码块、粗体与表格；可视化媒体流选择器支持多选（Ctrl/Shift 范围、拖动框选、Ctrl+A）与列表内 Tab 语义；画面区域弹窗支持真实画面预览与鼠标框选。 |
| 预设系统 | 内置预设与用户预设，JSON 导入导出；可保存为新预设或覆盖当前预设，用户预设支持拖拽排序；预设管理三栏在窄窗自动纵排；未编辑的预设字段原值保留、不自动改写。 |
| FFmpeg 版本管理 | 「设置 → FFmpeg 版本管理」列出当前目录、环境变量与自定义目录中的 FFmpeg/ffprobe/ffplay，显示版本、包含组件、共享或独立构建与所用功能；可为 8 个功能分别指定版本，未指定时按「主要编码任务 → 系统自动查找」回退；支持添加/拖入、移除自定义目录、拖动排序、重置功能与右键分配。 |
| 准备文件页 | 仅保留添加文件/文件夹、移除、加入编码队列与排序等核心控件，支持按后缀名升序/降序；表头与表体同色，列宽与内边距对齐原版界面。 |
| 编码队列 | 并发调度、暂停/恢复/停止、进度与日志；运行中与已暂停任务在卡片主行下方整行显示完整原始 FFmpeg 进度（底行不依赖「进度日志保留」设置；窄窗尾部省略、悬停查看全文）；在队列页拖入文件可按当前预设直接新建并开始任务，支持空白处拖动框选与表头拖动调整列宽；窗口大小/位置与列表列宽退出后保留，重启恢复；队列文件采用压缩存储并按预设内容去重，主/备双写，损坏时可从有效备份恢复；「设置 → 编码队列自恢复」默认开启，可自动保存并恢复未完成队列；右键菜单支持「定位输入」「定位输出」；批量添加、整表刷新与已完成文件大小查询在后台完成；日志可复制或导出为独立文件。 |
| 错误诊断 | 按内置 FFmpeg 错误规则匹配，给出关键日志与处理建议；失败弹窗显示退出码与建议，支持今日/本月/永久不再提示；日志可切换「仅错误信息」；ffprobe 探测失败等非编码退出场景不弹编码失败窗。 |
| 编码器与基准测试 | 内置视频/音频编码器与容器能力信息（AV2 分类条目为 `avmenc` 与 `libsvtav2`）；支持用合成片源对编码器做基准测试。 |
| 集成工具 | 合并、混流、抽流、VMAF 质量评测、比特率分析、Whisper 字幕命令生成。质量评测支持 PSNR/SSIM/XPSNR 逐帧实时图表与结果保存/恢复；VMAF 在评测进程完成后入图；可识别 Scoop `.shim` 启动器指向的真实 FFmpeg 与运行库。 |
| 表格与选择 | 队列、准备文件、文件选择器、质量结果与集成工具等共享表格仅在表体空白处（含选中项高亮框外侧边窄空白）左键单击清空选择，点击行/表头/滚动条/表格外区域或右键菜单不会误清；保留拖动框选、多选与排序，选中与悬停高亮在深浅主题下更清晰。 |
| 媒体与监控 | ffprobe 媒体信息；内嵌调试播放器（窗口内画面、后台音频、进度拖动）；CPU / 内存 / GPU 性能监控（Linux 与 Windows 均使用系统原生接口）。 |
| 设置与外观 | 简体中文界面，跟随系统 / 浅色 / 深色主题，UI 缩放 75%–200%（调整时保持逻辑工作区与窗口位置），六页设置（FFmpeg 版本管理、编码队列自恢复、界面显示、性能调度、功能设定、高级）；界面内容与滚动条之间采用统一间距；数据目录采用便携式管理（临时文件、缓存与日志都在数据目录内）；编码期间可阻止系统休眠或显示器关闭；支持单实例（Linux 本地套接字 / Windows 本机回环端口，默认端口按用户身份派生）；Windows 可执行文件内嵌文件版本信息。 |
| 本地时间与导出 | 输出文件名中的时间戳、质量评测导出的时间、队列日志挂钟时间与任务名中的时间按系统本地时区（含夏令时）生成；Windows 使用系统时区接口，Linux 等 Unix 系统解析系统时区数据。 |
| 浏览器 WebUI | 与桌面版共用同一套界面源码，经 WebAssembly 在浏览器运行；登录/会话、队列、准备、预设三栏、参数面板与预览、六工具（含 VMAF 逐模型检查）、监控、播放器、探针（ffprobe 原始输出）、基准、设置与关于均经同源服务端 API 工作；支持媒体根内文件浏览/下载与日志、预设导出；不提供本机文件访问、上传或系统级窗口操作；需宿主 FFmpeg 含相应组件（VMAF 逐模型检查需 libvmaf）。 |
| 键盘操作 | 主要交互面可仅用键盘完成：Tab/Shift+Tab 焦点遍历，列表/表格方向键与 Home/End/PageUp/PageDown 导航，Enter/Space 主操作，Shift+F10 打开菜单，拖拽排序可用 Alt+↑/↓ 替代；界面不绘制焦点环或焦点框，输入框保留输入光标/选区。媒体流选择器支持多选与列表内 Tab 切换勾选。有意例外见「已知限制」。 |

## 截图

| 起始页 | FFmpeg 版本管理 |
| --- | --- |
| ![起始页](docs/screenshots/page-start.png) | ![FFmpeg 版本管理](docs/screenshots/settings-ffmpeg-versions.png) |
| **编码队列** | **编码队列自恢复** |
| ![编码队列](docs/screenshots/page-queue.png) | ![编码队列自恢复](docs/screenshots/settings-queue-recovery.png) |
| **参数面板 · 参数总览** | **集成工具** |
| ![参数总览](docs/screenshots/param-overview.png) | ![集成工具](docs/screenshots/page-tools.png) |
| **性能监控** | **浅色主题** |
| ![性能监控](docs/screenshots/page-monitor.png) | ![浅色主题](docs/screenshots/theme-light-start.png) |

更多界面截图见 [docs/screenshots/](docs/screenshots/)，覆盖深色页面、浅色、滤镜弹窗与不同 UI 缩放组合。

## 下载与安装

从 [GitHub Releases](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases) 下载对应平台的压缩包，
解压后运行 `ffmpegfreeui-rs`（Windows 为 `ffmpegfreeui-rs.exe`）。各版本的变更记录与迁移说明也发布在 Releases 页面。

程序**不捆绑 FFmpeg**，运行前需要自行安装 `ffmpeg` 与 `ffprobe`（调试播放器可选 `ffplay` 用于音频）。
可在「设置 → FFmpeg 版本管理」中为不同功能指定不同目录或版本。FFmpeg 的许可证取决于你实际安装的构建，
请自行确认使用场景符合其许可。

| 平台 | 支持状态 |
| --- | --- |
| Linux（x86_64 / arm64） | 主要开发与实机验证平台，支持 X11 与 Wayland；x86_64 为完整验证平台；arm64 提供交叉构建产物，运行时验证状态见功能矩阵；Wayland 原生拖放暂不支持。 |
| Windows（x86_64 / arm64） | 一等支持目标，构建、平台集成与发布与 Linux 并行；提供 x86_64 与 arm64 桌面构建，x86_64 主要桌面能力已实机验证。浏览器 WebUI 与容器未在 Windows 实机验证；同机多用户端口隔离、逐进程 GPU、多显示器、系统缩放 125%/150%、Windows ARM64、Intel 集显、AMD GPU 等逐项验证状态见功能矩阵。 |
| macOS（arm64 / x86_64） | 实验性支持；提供 arm64 原生与 x86_64 交叉构建产物，构建未签名，首次启动可能被 Gatekeeper 拦截；运行时验证状态见功能矩阵。 |
| 浏览器 WebUI / Docker | 浏览器 WebUI 支持现代桌面浏览器（WebAssembly/WebGL）；容器镜像面向 Linux 主机，详见 [docs/DOCKER.md](docs/DOCKER.md)。移动/窄屏限制、浏览器与容器逐项验证状态见功能矩阵。 |

平台差异与逐项验证状态见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)。
macOS 若被 Gatekeeper 拦截，可对解压后的程序执行
`xattr -dr com.apple.quarantine ffmpegfreeui-rs` 后再启动。

## 浏览器 WebUI 与 Docker 部署

浏览器 WebUI 由 `ffmpegfreeui-rs-web` 服务提供，界面与桌面版复用同一套 Rust/egui 代码（WebAssembly 运行），所有操作都经同源服务端 API。容器镜像的应用层只包含 Web 服务与浏览器界面资源（运行时基础组件含 CA 证书、`tini` 与 `util-linux`），**不包含 FFmpeg**；需要挂载宿主机的 FFmpeg（`ffmpeg`、`ffprobe`，可选 `ffplay`）。

### Docker 部署

前提：Linux 主机，已安装 Docker 与 Docker Compose（或兼容的 Podman Compose）；准备可被容器用户读取/执行的宿主机 FFmpeg 目录，以及可写的 `data` 与 `media` 目录。镜像架构与运行要求见 [docs/DOCKER.md](docs/DOCKER.md) 与 Releases 页面。

在仓库根目录（包含 `Dockerfile` 与 `compose.yaml`）执行：

```sh
mkdir -p data media
# 1) 准备宿主机 FFmpeg 目录（建议静态构建、与镜像同架构、可被容器用户读取/执行）
# 2) 自建镜像并启动（示例中的密码请替换为实际值）；env UID/GID 必须保留，非 1000 宿主尤其如此
env UID=$(id -u) GID=$(id -g) \
  FFMPEG_DIR=/path/to/ffmpeg MEDIA_DIR="$PWD/media" \
  FFMPEGFREEUI_RS_WEB_PASSWORD='<强密码>' \
  docker compose up -d --build
```

也可以使用已发布镜像（镜像地址与标签见 GitHub Releases 页面）：

```sh
docker pull <registry>/<owner>/ffmpegfreeui-rs:<tag>
env UID=$(id -u) GID=$(id -g) \
  FFMPEGFREEUI_IMAGE='<registry>/<owner>/ffmpegfreeui-rs:<tag>' \
  FFMPEG_DIR=/path/to/ffmpeg MEDIA_DIR="$PWD/media" \
  FFMPEGFREEUI_RS_WEB_PASSWORD='<强密码>' \
  docker compose up -d --no-build
```

若发布镜像不可用（例如未公开或网络受限），请使用上面的源码构建方式，或把镜像源配置在宿主机的 Docker/Podman 中。

浏览器打开 `http://127.0.0.1:8080`，用配置的密码登录（没有默认密码；未配置密码时服务拒绝启动）。首次登录后：

1. 进入「设置 → FFmpeg 版本管理」，在容器内路径输入框添加 `/opt/ffmpeg` 并「添加并扫描」。
2. 为 8 个功能（主要编码任务、媒体信息、调试播放器、合并、混流、抽流、质量评测、比特率可视化）分配版本并保存。
3. 在「准备文件」与「编码队列」使用 `/media` 下的媒体文件；输出也在媒体根内，可在浏览器中下载。

容器挂载 `/data`（设置/预设/队列/认证/锁）、`/media`（媒体根）与 `/opt/ffmpeg:ro`（宿主机 FFmpeg）。默认以非 root 用户运行；快速开始命令通过 `env UID=$(id -u) GID=$(id -g)` 注入当前宿主用户（非 1000 宿主必须保留该 `env` 前缀，bash 中 `UID` 是只读变量）。compose 已映射 `PUID`/`PGID`（默认空值）；只有显式以 root 启动时才使用 `PUID`/`PGID` 修正 `/data` 属主，无需为这两个变量修改 compose 文件（root 启动方式见 [docs/DOCKER.md](docs/DOCKER.md)）。完整说明（只读根、PUID/PGID、反向代理、备份、互斥、故障排查）见 [docs/DOCKER.md](docs/DOCKER.md)；GPU 透传见下方小节与 [docs/DOCKER.md](docs/DOCKER.md) §6。

### Docker 中启用硬件编码（GPU 透传）

默认的 `docker compose up` **不向容器透传 GPU**，也不会自动探测宿主 GPU 或自动切换硬件编码器。要使用 **VAAPI/QSV/NVENC 硬件编码**，必须同时满足三个条件：

1. **设备/驱动透传**：把 `/dev/dri`（Intel/AMD）或 NVIDIA 设备/驱动提供进容器；
2. **宿主 FFmpeg 支持对应编码器**：挂载到 `/opt/ffmpeg` 的 FFmpeg 已编入相应编码器（如 `vaapi`/`qsv`/`nvenc`），并在「设置 → FFmpeg 版本管理」中登记、分配给对应功能；
3. **预设选择对应硬件编码器**：在预设的视频编码器中选择硬件编码器（如 `h264_vaapi`、`hevc_qsv`、`h264_nvenc`）。只透传设备但预设仍选软件编码器时，不会自动改用硬件。

**GPU 监控（含 NVML）是独立链路**：它另需宿主驱动/设备与 `utility` 能力（以及 `/sys`/DRM 等监控信息；见下表），不需要宿主 FFmpeg 编入编码器，也不需要在预设中选择硬件编码器；请与硬件编码分别验证。

| 平台/厂商 | 需要透传/配置 | 宿主前置 | 容器内验证示例 |
| --- | --- | --- | --- |
| Intel/AMD VAAPI/QSV | `devices: /dev/dri`、`group_add: render、video` | 宿主有 `/dev/dri`；FFmpeg 支持 `vaapi` 或 `qsv`；驱动已安装 | `docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders \| grep -E 'vaapi\|qsv'` |
| NVIDIA NVENC（编码）/ NVML（监控） | 宿主安装并配置 nvidia-container-toolkit；`gpus: all`（Compose 需支持该字段；旧版用 `deploy.resources.reservations.devices` 或 `docker run --gpus all` 等价方式）；`NVIDIA_DRIVER_CAPABILITIES=compute,utility,video`（或 `all`） | NVIDIA 驱动与容器运行时配置正常；FFmpeg 只需编入 `nvenc`；NVML/编码驱动库由 NVIDIA runtime 按能力注入 | `docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders \| grep nvenc`；宿主机 `nvidia-smi` 正常；实际编码验证运行时库 |
| GPU 监控（可选） | 追加 `/sys:/sys:ro`（`/proc` 容器默认已有）；NVIDIA NVML 监控另需 `NVIDIA_DRIVER_CAPABILITIES` 含 `utility` | 驱动/设备对容器可见；部分环境下 DRM/NVML 信息不可用 | 监控页查看；容器内可检查 `/sys/class/drm`（Intel/AMD）或运行时注入的 NVIDIA 设备/驱动信息 |

**NVIDIA capability 要点**：`NVIDIA_DRIVER_CAPABILITIES` 未设置时默认只注入 `utility,compute`，**不含 `video`**；NVENC 需要 `video`（挂载 `libnvidia-encode.so.1`/`libnvcuvid` 等编码库）和 `compute`（提供 CUDA/libcuda，NVENC 运行时需要）。请使用 `compute,utility,video`（或 `all`）：`compute` 提供 CUDA/libcuda，`utility` 提供 NVML 监控，`video` 提供编码库；仅设 `video` 会丢失 NVML，仅设 `utility,video` 会缺 `compute`/CUDA，可能导致仍无法完成 NVENC。这些驱动/NVML/编码库由 NVIDIA Container Toolkit 按能力从宿主驱动注入，**不是**挂载的 FFmpeg 目录的一部分；宿主 FFmpeg 只需含 `nvenc` 编码器。`gpus: all` 需要支持该字段的 Docker Compose；旧版可用 `deploy.resources.reservations.devices` 或 `docker run --gpus all` 等价方式。

**GPU 监控可用性不等于编码可用性**：监控可能因缺少 `/sys`、DRM 或 NVML 显示「不可用」，但硬件编码仍可用；反之，透传了设备也不代表宿主 FFmpeg 已编入对应编码器。两者请分别验证。

#### 修改 `compose.yaml`

在仓库根目录打开 `compose.yaml`，找到 `# === 可选：GPU / 硬件编码透传（默认关闭；未在 GPU 环境实机验证） ===` 分区：

- **Intel/AMD VAAPI/QSV**：取消 `devices:` 与 `group_add:` 两段（共 5 行）注释（`/dev/dri:/dev/dri`、`render`、`video`），使 `web` 服务包含：

  ```yaml
  devices:
    - /dev/dri:/dev/dri
  group_add:
    - render
    - video
  ```

- **NVIDIA NVENC（编码）/ NVML（监控）**：先在宿主机安装并配置 nvidia-container-toolkit；取消 GPU 分区中 `# gpus: all` 一行，并取消 `environment` 中 `# NVIDIA_DRIVER_CAPABILITIES: compute,utility,video` 一行（或在现有 `environment` 中加入该键）：

  ```yaml
  # web.environment
  NVIDIA_DRIVER_CAPABILITIES: compute,utility,video
  # web 服务
  gpus: all
  ```

- **GPU 监控**：如需要，把 `- /sys:/sys:ro` 追加到 `web.volumes` 列表中（合并到现有 `volumes:`，不要重复写 `volumes:` 键）。
- 确认 `/opt/ffmpeg` 已挂载含目标硬件编码器的宿主 FFmpeg（通过 `FFMPEG_DIR=/path/to/ffmpeg`）。

需要同时使用多个厂商时保留对应的多组设置；它们能否同时工作取决于宿主驱动、容器运行时与 Compose 支持，本项目未实机验证。修改后重建并启动容器（设备/环境变化需要重建；`up -d` 通常会自动重建，必要时显式加 `--force-recreate`）：

```sh
env UID=$(id -u) GID=$(id -g) docker compose up -d
# 若仍沿用旧容器配置：
env UID=$(id -u) GID=$(id -g) docker compose up -d --force-recreate
```

**root + PUID/PGID 的注意点**：默认非 root 启动时，`group_add` 的 `render`/`video` 组会传给进程；若显式以 root 启动并用 `PUID`/`PGID` 降权，入口的 `setpriv --clear-groups` 会清空补充组，导致 `/dev/dri` 设备组权限丢失。**GPU 透传请优先使用默认非 root 模式**；必须 root 启动时，应改用非 root 或自行保证降权后的用户仍可访问设备（见 [docs/DOCKER.md](docs/DOCKER.md) §3、§6）。

#### 验证是否生效

1. **宿主**：`ls -l /dev/dri` 确认设备存在；`ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'` 确认宿主 FFmpeg 支持对应编码器（NVIDIA 另确认 `nvidia-smi` 正常）。
2. **容器设备与 FFmpeg**：`docker compose exec web ls -l /dev/dri`（Intel/AMD）或检查 NVIDIA 设备；`docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'` 确认挂载进容器的 FFmpeg 含目标编码器（NVIDIA 的 `-encoders` 只能证明编译支持，还需确认 `NVIDIA_DRIVER_CAPABILITIES` 含 `compute,utility,video` 并以真实编码验证运行时库可加载）。
3. **Web 配置**：在「设置 → FFmpeg 版本管理」确认 `/opt/ffmpeg` 已扫描，并将主要编码任务等功能分配给该 FFmpeg。
4. **实际编码**：在预设中选择对应硬件编码器，运行编码器基准测试或一条真实编码任务；在队列任务日志中核对编码器初始化、所选编码器和输出。监控页仅用于观察 GPU 状态，不能代替编码器验证。

#### 常见失败原因

| 现象 | 排查方向 |
| --- | --- |
| 容器内没有 `/dev/dri`，或报无法创建 VAAPI/QSV 设备 | 未取消 `devices:`/`group_add:` 注释，或修改后未重建容器；检查宿主 `/dev/dri` 与驱动；确认 FFmpeg 编入 vaapi/qsv。 |
| `/dev/dri/renderD128` 权限不足 | 未加入 `render`/`video` 组，或用了 root + `PUID`/`PGID` 导致补充组被清空；优先默认非 root 并保留 `group_add`。 |
| NVIDIA 报缺少 `libcuda.so`、无可用 NVENC 设备 | 未安装/配置 nvidia-container-toolkit、未设置 `gpus: all`，或 `NVIDIA_DRIVER_CAPABILITIES` 缺少 `compute`（CUDA/libcuda）；确认宿主 `nvidia-smi` 正常并用 `compute,utility,video`（或 `all`）重建容器。 |
| NVIDIA 报 `Cannot load libnvidia-encode.so.1`、`libnvcuvid` 缺失或找不到 NVENC 设备 | `NVIDIA_DRIVER_CAPABILITIES` 未设置或缺少 `video`/`compute`（默认仅 `utility,compute` 缺 `video`；仅 `utility,video` 缺 `compute`）；设为 `compute,utility,video`（或 `all`）并重建容器（`utility` 保留 NVML 监控，仅 `video` 会丢失 NVML）。 |
| 容器内 FFmpeg 的 `-encoders` 没有 `*_vaapi`/`*_qsv`/`*_nvenc` | 挂载的 FFmpeg 构建不含对应编码器；换用含该编码器的 FFmpeg 后重新扫描/分配；应用不会自动补齐。 |
| 编码器在 FFmpeg 中存在，但任务仍走软件编码 | 预设没有选择对应硬件编码器，或功能分配指向了另一个 FFmpeg；检查预设、任务命令行和任务日志。 |
| 监控页 GPU 不可用，或监控可用但编码失败 | 两者依赖不同：监控需要 `/sys`/DRM/NVML 等，编码需要设备透传 + FFmpeg 编码器 + 预设选择；按上表分别验证，不能互相推断。 |

> 硬件编码成功路径、GPU 容器运行与真实 GPU 监控**未在本机实机验证**；以上为配置与验证方法，实际可用性取决于宿主设备、驱动、容器运行时、FFmpeg 构建与预设选择。请以宿主 `ffmpeg -encoders`、容器内验证结果与任务日志为准。

### 浏览器版要点

- **功能范围**：队列、准备、预设三栏、完整参数面板与预览、六工具（VMAF「检查其他 VMAF 模型」由服务端 FFmpeg 执行，需要宿主 FFmpeg 含 libvmaf）、监控、基准、播放器（浏览器原生 `<video>`/`<audio>`，支持浏览器可解码格式）、探针（显示服务端 ffprobe 原始输出）、设置与关于。
- **文件**：只能浏览/选择服务端媒体根内的文件；不提供上传、系统级拖放或新建目录。日志/预设导出通过浏览器下载；预设导入通过浏览器文件选择读取 JSON 文本。
- **登录与生命周期**：单用户密码登录；登出只结束当前浏览器会话，服务和队列继续；浏览器页面没有窗口、退出或停服控件，停止服务请在容器/宿主机执行（如 `docker compose down`）。
- **浏览器本地偏好**：主题、缩放、字体与动画保存在浏览器 localStorage（键 `ffmpegfreeui.web.ui.v1`）；布局/列宽不跨刷新持久化；刷新页面会丢失未保存的表单（有未保存的预设/参数修改时浏览器会提示离开）。
- **桌面专属能力**（窗口标题栏/边框/后端/关闭行为、系统防休眠、提示音、自动切换参数面板、独立参数面板、数据目录/缓存清理、预置 extras JSON 导入导出、Whisper 另存为、队列性能计数器等）在浏览器版静默隐藏或禁用；界面不显示额外的平台说明。
- **数据目录互斥**：桌面版与浏览器版共用同一数据目录格式；同一 `/data` 不能同时被桌面版与 Web 服务使用，切换前请先停止另一方。队列、设置与认证数据保存在数据目录中。
- **安全与网络**：应用默认只监听回环地址，compose 默认只将端口发布到宿主回环；部署到局域网或反向代理前请阅读 [SECURITY.md](SECURITY.md) 与 [docs/DOCKER.md](docs/DOCKER.md)。TLS 在反向代理终止时设置 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1`；若代理改写 Host，将浏览器完整 Origin 加入 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`（精确匹配，不要使用通配符）。`--web-no-auth` 仅用于本机直连调试，不能用于对外暴露。镜像与文档不写具体镜像源、代理或凭据；受限网络请在本机 Docker/Podman 配置镜像源，不要把含凭据的配置写入仓库、compose 或环境文件。

更多容器配置、浏览器差异与逐项验证状态见 [docs/DOCKER.md](docs/DOCKER.md)、[docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md) 与 Releases 页面。

## 快速开始

1. 安装 FFmpeg，并确认 `ffmpeg -version` 可用；打开「设置 → FFmpeg 版本管理」确认自动发现的目录，如有自定义构建可添加目录，并按需为各功能分配版本。
2. 启动程序：

   ```bash
   ./ffmpegfreeui-rs
   ./ffmpegfreeui-rs --data-dir ./data   # 指定数据目录
   ./ffmpegfreeui-rs --help              # 查看全部启动选项
   ```

3. 在「准备文件」页加入输入文件，选择或调整预设参数，然后加入编码队列开始编码；也可以把文件直接拖到编码队列页，按当前预设新建并开始任务。

### 数据目录与设置

默认数据目录是可执行文件同目录下的 `data/`，其中保存 `Settings.json`、`QueueTasks.json`（及其备份）、预设目录、日志缓存与运行时临时文件；
可用 `--data-dir` 指定其他目录。程序采用便携式文件管理，运行时的临时文件、缓存与日志都写入数据目录。
备份或迁移整个数据目录即可同时保留设置、预设与队列。

队列恢复由「设置 → 编码队列自恢复」控制：开启时（默认）自动保存并恢复未完成队列；关闭时停止保存并删除队列缓存，
当前内存队列保留，重新开启后按当前队列重建；关闭后重启不会恢复队列。

## 从源码构建

需要 **Rust stable** 与系统 C 工具链（Linux / macOS 通常已具备 `cc`；Windows 使用 MSVC 构建工具）。

```bash
cargo build --release -p ffmpegfreeui-rs-app
```

产物为 `target/release/ffmpegfreeui-rs`，debug 构建的产物在 `target/debug/`。

浏览器界面与 Web 服务需额外构建（构建本身不需要 Node）：

```bash
cargo build --release -p ffmpegfreeui-rs-web
./scripts/build-webui-wasm.sh   # 生成浏览器静态资源到 web/dist
```

生成 WASM 需要 `wasm32-unknown-unknown` 目标与构建脚本要求的 `wasm-bindgen` CLI（版本以构建脚本与 `Cargo.lock` 校验为准）；`scripts/web-e2e.sh` 的浏览器测试才使用 Node 与 Playwright。容器构建会自动完成上述步骤，见 [docs/DOCKER.md](docs/DOCKER.md)。

> 仓库内的构建脚本以类 Unix shell 为前提；Windows 原生环境请使用等价的 `cargo` 命令，
> 或直接使用 CI 与 Release 产物。环境依赖与开发约定见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 已知限制

- **外部 FFmpeg 依赖**：不捆绑 FFmpeg，可用编码器、滤镜与质量模型取决于你安装的 FFmpeg 版本和组件；可在「设置 → FFmpeg 版本管理」中为不同功能指定不同目录或版本。
- **FFmpeg 版本管理**：自动发现程序目录（含 `ffmpeg` 子目录）、`PATH` 与常见系统路径，以及手动添加的自定义目录；Windows 仅读取进程 `PATH`，不读取注册表 Machine/User 级环境变量。未指定功能的版本按「主要编码任务 → 系统自动查找」回退；目录缺少所需组件时对应功能不可用并标注原因。子进程继承应用当前目录，相对路径按应用当前目录解析，帧服务器模板以可执行文件目录为基准。
- **队列文件与自恢复**：队列文件采用压缩存储、按预设内容去重与主/备双写；文件损坏时优先使用有效备份，两份都不可用时提示启动错误；若损坏文件无法归档，会保留原文件并在本次会话暂停自动保存。关闭自恢复会删除主队列、备份与临时缓存，重新开启时按当前内存队列重建。
- **分段编码**：仅支持标准单次编码与恒定帧率；启用前请确认预设不含剪辑区间、帧服务器、二次编码、特殊输出、完全自写或指定位置自定义参数、自定义或非内置滤镜、流复制/禁用/指定其它视频流、帧率覆盖等冲突，否则加入队列或启动时会被拒绝。输出文件旁会生成 `.3fui-` 开头的检查点目录（32 位十六进制）并占用磁盘空间；成功完成后清理本次引用的分段、清单与索引及空目录，停止/失败时保留以便重跑复用；修改任务、输入、预设、FFmpeg 或输出目录后不会复用旧段；不自动续跑，也不自动清理孤立目录。分段暂存为 MP4，编码器、容器与 ffprobe 数据哈希能力有限制。合并阶段进度会从 0 重新走到 100%。详见 [功能矩阵](docs/FEATURE-MATRIX.md)。
- **输出安全**：启动前拒绝输出与输入相同的常规任务；同一输出文件在任务间互斥（含非自动命名任务）；自动命名会避让运行中/可自动开始的任务与已被占用的候选；失败清理只针对本阶段新建且无其它任务正在使用的普通单次/二遍 `.mp4`，边角场景可能报错或保留失败输出。自动命名模式下若无法确定输出容器或输出路径，任务会在启动前失败并写入日志，不自动回退 `.mp4`；请显式选择输出容器，或使用自定义输出/完全自写参数。
- **时间输入**：纯数字为秒，支持 `mm:ss`、`hh:mm:ss`（可带小数）；拒绝负数、非有限与越界值；含小时段时分钟需小于 60（`1:60:00`、`1:60` 非法，`90:00` 合法）。剔除中间为左闭右开，掐头去尾出点按媒体总时长封顶；空剪辑区间不额外探测总时长。
- **错误诊断与弹窗**：按内置 FFmpeg 错误规则匹配，未命中时给出通用建议并保留关键日志；建议文案为独立撰写。失败弹窗显示退出码与建议，仅用于非 ffprobe 的 FFmpeg 阶段非零退出；ffprobe 失败、启动准备/校验/等待失败等不弹该窗，分段准备阶段失败只在任务错误与日志中提示。部分硬件初始化错误（例如 `Failed to create a VAAPI device.`）可能只得到通用建议，请以关键日志与完整日志为准。日志的「仅错误信息」过滤、错误行着色与弹窗内容随规则匹配变化；今日/本月/永久不再提示可用。
- **参数总览与高亮**：参数总览按视频/音频/其它类别着色，警告整行醒目显示；命令行模板与查看参数支持语法高亮（超长文本跳过着色）；预设管理预览右栏保持纯文本。
- **Windows**：提供 x86_64 与 arm64 桌面构建；x86_64 主要桌面能力已实机验证。浏览器 WebUI 与容器未在 Windows 实机验证；同机多用户端口隔离、逐进程 GPU、多显示器、系统缩放 125%/150% 的真实系统 DPI 切换、Windows ARM64、Intel 集显、AMD GPU 等逐项验证状态见功能矩阵。真实资源管理器物理拖放、表头拖动/框选的物理鼠标验收未单独记录。
- **Linux arm64**：提供交叉构建产物，运行时验证状态见功能矩阵。
- **macOS**：实验性支持、构建未签名，原生 GPU 监控尚未实现；提供 arm64 原生与 x86_64 交叉构建产物，运行时验证状态见功能矩阵。
- **界面缩放、滚动与图片**：修改 UI 缩放后普通窗口会按倍率调整尺寸并保持左上位置，最大化/全屏在还原后套用；滑块松开后生效；不提供浏览器式 `Ctrl/Cmd + ±/0` 缩放。小屏或工作区不足时优先保持最小逻辑工作区并只提示一次（Windows 使用精确工作区，其它平台按显示器尺寸近似；Wayland 不保证绝对位置）。页面/面板滚动固定每格 40 设备像素，不读取系统「每次滚动行数」，系统设置为 0 时页面仍可滚动；日志、列表、表格、文本框与下拉遵循系统行数设置（Windows 可读取；Linux/macOS 无统一设置，保持默认）；质量值滚轮微调仍一格一步。裁剪预览与大背景加载使用 CPU 高质量缩小（三次卷积），不改变裁剪范围；不提供最近邻放大检视；CPU 耗时可能增加。真实系统 DPI 切换未验证。150%/200% 缩放下，质量评测页底部按钮需要滚动页面到达；起始页「版本与数据」卡的长标签在该档位会省略显示。
- **本地时间**：输出文件名时间戳、导出时间、队列日志挂钟时间与任务名时间使用系统本地时区（含夏令时）；无法读取或解析系统时区时回退 UTC。
- **VMAF 模型与实时图表**：质量评测的 PSNR/SSIM/XPSNR 可在评测过程中逐帧显示；VMAF 受 FFmpeg/libvmaf 输出方式限制，只能在评测进程结束后显示曲线，运行中不提供分块预览。VMAF 运行时模型列表取决于你的 FFmpeg 构建：使用发行版分体 FFmpeg（`ffmpeg` 与 `libvmaf` 位于不同目录）时模型列表可能为空；无 libvmaf 时 VMAF 与「检查其他 VMAF 模型」不可用，页面显示服务端能力错误或空结果。模型列表为空时 AUTO 会准备失败并只将 VMAF 项标失败，请手动指定可用模型，或改用包含内置模型与 libvmaf 的完整静态 FFmpeg 构建。HDR 模型可能只列出名称，实际能否运行取决于 FFmpeg/libvmaf 的 HDR 支持。
- **浏览器 WebUI**：需要支持 WebAssembly 与 WebGL 的现代浏览器（WebGL2 优先，WebGL1 可作为回退；WebGL 完全不可用时启动页会显示错误，无法进入界面）。以桌面宽度为主：375px 宽度下主内容与顶栏操作不可用，768px 下复制路径按钮与表格右侧列仍可能被裁切；不支持手机/窄屏布局。浏览器版不提供本地文件访问、上传、系统级拖放、新建目录、内嵌 ffplay 播放器或自定义解码，仅支持浏览器可解码的媒体格式；播放由浏览器原生控件负责。Canvas 绘制界面使辅助技术、密码管理器与部分浏览器扩展无法读取控件语义与自动填充；真实中文输入法、屏幕阅读器与真机触摸/软键盘未验证。刷新或关闭标签页会中断当前页面的未保存表单、选择与播放；服务与队列继续运行。队列表格不跨刷新保留列宽/布局，界面偏好仅保存在当前浏览器；队列日志的性能计数器行在浏览器版隐藏。VMAF「检查其他 VMAF 模型」需要宿主 FFmpeg 含 libvmaf 与可用模型；无 libvmaf 时显示服务端扫描/检查错误或空结果，无 FFmpeg 时对应操作明确不可用。桌面专属能力与设置项静默隐藏或禁用，界面不显示额外的平台说明。
- **容器镜像**：镜像不包含 FFmpeg、Node.js 或 X11/wgpu 依赖；必须挂载宿主 FFmpeg（建议静态构建、架构匹配、可执行）并在「FFmpeg 版本管理」添加与分配 8 个功能，未挂载时页面/队列/工具/探针明确不可用。数据目录 `/data` 可写；媒体卷与 FFmpeg 挂载的属主由宿主负责。只读根需同时保留 `/data`、`/media` 卷与 `/tmp` 临时文件系统。GPU/硬件编码、arm64 运行、反向代理 TLS 等以实际环境和宿主 FFmpeg 能力为准。在显式 root 启动并使用 `PUID`/`PGID` 时，入口会以 `setpriv --clear-groups` 降权，补充组（如 `render`/`video`）不会保留；此时 GPU 透传请改用非 root 用户模式或自行保证设备权限。容器镜像与文档不写具体镜像源/代理/凭据，也不复制/依赖本地 Cargo 配置；受限网络请使用本机容器运行时的镜像源配置。完整部署选项与验证状态见 [docs/DOCKER.md](docs/DOCKER.md) 与功能矩阵。
- **表格与选择**：表格列宽只能通过拖动表头内部列边界调整，最左/最右边界不可拖动；窗口较窄或缩放较高时采用压缩列，不提供横向滚动。表格与媒体流选择器支持拖动框选，但拖动到列表边缘不会自动滚动，长列表请配合滚动或键盘导航。
- **系统字体**：设置中的全局字体仅 Linux 通过 fontconfig 加载；Windows/macOS 暂不支持系统字体加载，回退到捆绑的 HarmonyOS Sans SC。
- **Wayland 拖放**：Wayland 原生后端不支持从文件管理器拖放文件；请使用「浏览文件/文件夹」、粘贴路径，或切换到 X11 / XWayland。
- **调试播放器**：视频在应用窗口内嵌播放，音频由后台 `ffplay` 输出，不弹出外部播放器窗口；画面按固定解码尺寸缩放显示，音画同步为尽力而为，未安装 `ffplay` 时只播放画面。
- **系统状态保持**：依赖系统能力（Linux `systemd-inhibit`、macOS `caffeinate`、Windows 系统接口）；命令或权限不可用时自动降级为不阻止休眠，并提示一次。
- **单实例**：Windows 使用本机回环端口，默认端口按用户身份稳定派生；可用 `FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT` 覆盖（非法值回退派生端口）；「同机多用户同时运行互不干扰」的隔离设计尚未在双用户环境实机确认。
- **GPU 监控为尽力而为**：驱动缺失、权限不足或不支持的设备会显示「不可用」并自动降级；具体硬件与验证状态见功能矩阵。
- **可写目录**：默认数据目录位于可执行文件同目录的 `data/`；若程序放在只读目录（例如 Windows 的 Program Files），请用 `--data-dir` 指定可写目录，否则保存设置、队列与输出文件可能失败。
- **编码器基准测试**：没有首帧时会触发超时保护，极慢的硬件编码器可能被提前终止。
- **任务日志选择模式**：超大日志首次进入「选择文本」会有一次性的布局开销，默认的虚拟化视图不受影响；导出日志写入当前任务与当前显示模式过滤后的内容。
- **键盘操作**：主要交互面可仅用键盘完成（Tab/Shift+Tab、方向键与 Home/End/PageUp/PageDown、Enter/Space、Shift+F10 菜单、拖拽排序的 Alt+↑/↓ 替代）；媒体流选择器支持多选与列表内 Tab 切换勾选。仍有意的鼠标专用项：任务日志文本选区、系统级文件拖放、只读图表/波形可视化、慢速点击重命名；画面区域框选以鼠标拖拽为主，键盘可聚焦预览后用方向键移动、Ctrl+方向键缩放选区。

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
