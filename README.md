# ffmpegfreeui-rs

简体中文、跨平台的 **FFmpeg 图形界面**，使用 Rust + egui 编写。它把「加入文件 → 调整参数 → 存取预设 →
加入编码队列 → 编码与监控」串成一条完整工作流，让日常转码与压制不必再记忆命令行参数。

本项目是 FFmpegFreeUI（3FUI）的独立跨平台重实现，由第三方开发者维护，**非原作者、非官方项目**。

[![Release](https://img.shields.io/github/v/release/NagatoAsa/ffmpegfreeui-rs)](https://github.com/NagatoAsa/ffmpegfreeui-rs/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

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
解压后运行 `ffmpegfreeui-rs`（Windows 为 `ffmpegfreeui-rs.exe`）。各版本的变更记录也发布在 Releases 页面。

程序**不捆绑 FFmpeg**，运行前需要自行安装 `ffmpeg` 与 `ffprobe`（桌面调试播放器可选 `ffplay` 用于音频）。
请确认这些程序在当前用户下可执行：Unix 上可直接运行或执行 `chmod +x ffmpeg ffprobe`；Windows 无需 chmod。
可在「设置 → FFmpeg 版本管理」中为不同功能指定不同目录或版本。FFmpeg 的许可证取决于你实际安装的构建，
请自行确认使用场景符合其许可。

提供 Linux（x86_64 / arm64）、Windows（x86_64 / arm64）与 macOS（arm64 / x86_64，未签名、实验性）构建。
平台差异与逐项状态见 [docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)；已知限制见
[docs/KNOWN-LIMITATIONS.md](docs/KNOWN-LIMITATIONS.md)。
macOS 若被 Gatekeeper 拦截，可对解压后的程序执行
`xattr -dr com.apple.quarantine ffmpegfreeui-rs` 后再启动。

## 浏览器 WebUI 与 Docker 部署

浏览器 WebUI 由 `ffmpegfreeui-rs-web` 服务提供，界面与桌面版复用同一套 Rust/egui 代码（WebAssembly 运行），
所有操作都经同源服务端 API。容器镜像的应用层只包含 Web 服务与浏览器界面资源，**不包含 FFmpeg**；
需要挂载宿主机的 `ffmpeg` 与 `ffprobe`。WebUI 的 FFmpeg 功能表为 **7 项**：主要编码任务、媒体信息、合并、混流、
抽流、质量评测、比特率可视化（不含调试播放器；服务端内部枚举仍保留第 8 项以兼容旧配置，WebUI 不显示；桌面版保留调试播放器）。

### Docker 最小部署（发布镜像）

前提：Linux 主机，已安装 Docker 与 Docker Compose（或兼容的 Podman Compose）；准备可被容器用户读取/执行的
宿主机 FFmpeg 目录，以及可写的 `data` 与 `media` 目录。

1. 获取本仓库（包含 `compose.yaml` 与 `compose.build.yaml`），进入仓库根目录。
2. 准备数据、媒体与宿主 FFmpeg 目录，并确认 FFmpeg 可执行：

   ```sh
   mkdir -p data media ffmpeg
   cp /path/to/ffmpeg /path/to/ffprobe ./ffmpeg/
   chmod +x ./ffmpeg/ffmpeg ./ffmpeg/ffprobe
   ```

3. 编辑 `compose.yaml`（直接改 YAML，无需导出环境变量）：
   - `image`：使用 `ghcr.io/nagatoasa/ffmpegfreeui-rs:<版本号>`（`<版本号>` 取 Release 标签；也可用 `:latest`）；
     受限网络需要换镜像源时**只改这一行**。
   - `ports`：默认 `127.0.0.1:8080:8080`（仅回环；局域网/反向代理见 [docs/DOCKER.md](docs/DOCKER.md)）。
   - `environment`：把 `FFMPEGFREEUI_RS_WEB_PASSWORD` 的**留空值改为强密码**；留空会拒绝启动，没有默认密码。
   - `volumes`：默认 `./data:/data`、`./media:/media`、`./ffmpeg:/opt/ffmpeg:ro`，按需修改左侧宿主路径。
   - `user`：默认 `"1000:1000"`；宿主用户不是 1000 时按 [docs/DOCKER.md](docs/DOCKER.md) 调整 `user` 或目录属主。
4. 启动并访问：

   ```sh
   docker compose up -d
   ```

   浏览器打开 `http://127.0.0.1:8080`，用配置的密码登录。首次登录后进入「设置 → FFmpeg 版本管理」，
   输入容器内路径 `/opt/ffmpeg` 并「添加并扫描」，为 7 个功能分配版本并保存；随后在「准备文件」「编码队列」
   使用 `/media` 下的媒体文件。输出位于媒体根内时可在浏览器中下载。

5. 数据、媒体与 FFmpeg 的挂载说明、密码文件、反向代理、只读根、备份升级与故障排查见
   [docs/DOCKER.md](docs/DOCKER.md)。

### 从源码构建容器镜像

仍按上面的步骤编辑 `compose.yaml` 的端口、密码、卷与 `user`，然后使用源码构建 overlay：

```sh
docker compose -f compose.yaml -f compose.build.yaml up -d --build
```

`compose.yaml` 是发布镜像版，`compose.build.yaml` 只提供本机构建；构建需要 Dockerfile 与仓库源码，
不需要 Node。受限网络的构建源配置在本机容器运行时，不要把凭据写入仓库、compose 或日志。

### Docker 中启用硬件编码（GPU 透传）

默认的 `compose.yaml` **不向容器透传 GPU**，也不会自动探测宿主 GPU 或自动切换硬件编码器。要使用
**VAAPI/QSV/NVENC 硬件编码**，必须同时满足三个条件：

1. **设备/驱动透传**：把 `/dev/dri`（Intel/AMD）或 NVIDIA 设备/驱动提供进容器；
2. **宿主 FFmpeg 支持对应编码器**：挂载到 `/opt/ffmpeg` 的 FFmpeg 已编入相应编码器（如 `vaapi`/`qsv`/`nvenc`），
   并在「设置 → FFmpeg 版本管理」中登记、分配给对应功能；
3. **预设选择对应硬件编码器**：在预设的视频编码器中选择硬件编码器（如 `h264_vaapi`、`hevc_qsv`、`h264_nvenc`）。
   只透传设备但预设仍选软件编码器时，不会自动改用硬件。

**GPU 监控（含 NVML）是独立链路**：它另需宿主驱动/设备与 `utility` 能力（以及 `/sys`/DRM 等监控信息；见下表），
不需要宿主 FFmpeg 编入编码器，也不需要在预设中选择硬件编码器；请与硬件编码分别检查。

| 平台/厂商 | 需要透传/配置 | 宿主前置 | 容器内检查示例 |
| --- | --- | --- | --- |
| Intel/AMD VAAPI/QSV | `devices: /dev/dri`、`group_add: render、video` | 宿主有 `/dev/dri`；FFmpeg 支持 `vaapi` 或 `qsv`；驱动已安装 | `docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders \| grep -E 'vaapi\|qsv'` |
| NVIDIA NVENC（编码）/ NVML（监控） | 宿主安装并配置 nvidia-container-toolkit；`gpus: all`（Compose 需支持该字段；旧版用 `deploy.resources.reservations.devices` 或 `docker run --gpus all` 等价方式）；`NVIDIA_DRIVER_CAPABILITIES=compute,utility,video`（或 `all`） | NVIDIA 驱动与容器运行时配置正常；FFmpeg 只需编入 `nvenc`；NVML/编码驱动库由 NVIDIA runtime 按能力注入 | `docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders \| grep nvenc`；宿主机 `nvidia-smi` 正常；实际编码检查运行时库 |
| GPU 监控（可选） | 追加 `/sys:/sys:ro`（`/proc` 容器默认已有）；NVIDIA NVML 监控另需 `NVIDIA_DRIVER_CAPABILITIES` 含 `utility` | 驱动/设备对容器可见；部分环境下 DRM/NVML 信息不可用 | 监控页查看；容器内可检查 `/sys/class/drm`（Intel/AMD）或运行时注入的 NVIDIA 设备/驱动信息 |

**NVIDIA capability 要点**：`NVIDIA_DRIVER_CAPABILITIES` 未设置时默认只注入 `utility,compute`，**不含 `video`**；
NVENC 需要 `video`（挂载 `libnvidia-encode.so.1`/`libnvcuvid` 等编码库）和 `compute`（提供 CUDA/libcuda，NVENC 运行时需要）。
请使用 `compute,utility,video`（或 `all`）：`compute` 提供 CUDA/libcuda，`utility` 提供 NVML 监控，`video` 提供编码库；
仅设 `video` 会丢失 NVML，仅设 `utility,video` 会缺 `compute`/CUDA，可能导致仍无法完成 NVENC。这些驱动/NVML/编码库由
NVIDIA Container Toolkit 按能力从宿主驱动注入，**不是**挂载的 FFmpeg 目录的一部分；宿主 FFmpeg 只需含 `nvenc` 编码器。
`gpus: all` 需要支持该字段的 Docker Compose；旧版可用 `deploy.resources.reservations.devices` 或 `docker run --gpus all` 等价方式。

**GPU 监控可用性不等于编码可用性**：监控可能因缺少 `/sys`、DRM 或 NVML 显示「不可用」，但硬件编码仍可用；
反之，透传了设备也不代表宿主 FFmpeg 已编入对应编码器。两者请分别检查。

在 `compose.yaml` 的 `web` 服务中按需追加以下配置（`compose.yaml` 是发布镜像版，直接编辑 YAML）：

- **Intel/AMD VAAPI/QSV**：

  ```yaml
  devices:
    - /dev/dri:/dev/dri
  group_add:
    - render
    - video
  ```

- **NVIDIA NVENC（编码）/ NVML（监控）**：先在宿主机安装并配置 nvidia-container-toolkit，然后在 `services.web` 的现有 `environment` 中追加 `NVIDIA_DRIVER_CAPABILITIES`（不要重复 `environment:` 键），并添加 `gpus: all`：

  ```yaml
  environment:
    NVIDIA_DRIVER_CAPABILITIES: compute,utility,video
  gpus: all
  ```

- **GPU 监控**：如需要，把 `- /sys:/sys:ro` 追加到 `web.volumes` 列表中（合并到现有 `volumes:`，不要重复键）。
- 确认 `/opt/ffmpeg` 挂载含目标硬件编码器的宿主 FFmpeg（`./ffmpeg` 或你修改后的宿主路径）。

需要同时使用多个厂商时保留对应的多组设置；它们能否同时工作取决于宿主驱动、容器运行时与 Compose 支持。
修改后重建并启动容器（设备/环境变化需要重建；`up -d` 通常会自动重建，必要时显式加 `--force-recreate`）：

```sh
docker compose up -d
# 如仍沿用旧容器配置：
docker compose up -d --force-recreate
```

**设备组权限**：默认非 root 启动时，`group_add` 的 `render`/`video` 组会传给进程；若把 `user` 改为 root，
需自行保证设备权限（详见 [docs/DOCKER.md](docs/DOCKER.md) 的权限与 GPU 说明）。GPU 透传优先使用默认非 root 模式。

**检查是否生效**：

1. **宿主**：`ls -l /dev/dri` 确认设备存在；`ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'` 确认宿主 FFmpeg
   支持对应编码器（NVIDIA 另确认 `nvidia-smi` 正常）。
2. **容器设备与 FFmpeg**：`docker compose exec web ls -l /dev/dri`（Intel/AMD）或检查 NVIDIA 设备；
   `docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'` 确认挂载进容器的
   FFmpeg 含目标编码器（NVIDIA 的 `-encoders` 只能证明编译支持，还需确认 `NVIDIA_DRIVER_CAPABILITIES` 含
   `compute,utility,video` 并以真实编码检查运行时库可加载）。
3. **Web 配置**：在「设置 → FFmpeg 版本管理」确认 `/opt/ffmpeg` 已扫描，并将主要编码任务等功能分配给该 FFmpeg。
4. **实际编码**：在预设中选择对应硬件编码器，运行编码器基准测试或一条真实编码任务；在队列任务日志中核对编码器初始化、
   所选编码器和输出。监控页仅用于观察 GPU 状态，不能代替编码器检查。

**常见失败原因**：

| 现象 | 排查方向 |
| --- | --- |
| 容器内没有 `/dev/dri`，或报无法创建 VAAPI/QSV 设备 | 未添加 `devices:`/`group_add:`，或修改后未重建容器；检查宿主 `/dev/dri` 与驱动；确认 FFmpeg 编入 vaapi/qsv。 |
| `/dev/dri/renderD128` 权限不足 | 未加入 `render`/`video` 组，或 root 启动导致补充组权限失效；优先默认非 root 并保留 `group_add`；按 `getent group render video` 核对组名。 |
| NVIDIA 报缺少 `libcuda.so`、无可用 NVENC 设备 | 未安装/配置 nvidia-container-toolkit、未设置 `gpus: all`，或 `NVIDIA_DRIVER_CAPABILITIES` 缺少 `compute`（CUDA/libcuda）；确认宿主 `nvidia-smi` 正常并用 `compute,utility,video`（或 `all`）重建容器。 |
| NVIDIA 报 `Cannot load libnvidia-encode.so.1`、`libnvcuvid` 缺失或找不到 NVENC 设备 | `NVIDIA_DRIVER_CAPABILITIES` 未设置或缺少 `video`/`compute`（默认仅 `utility,compute` 缺 `video`；仅 `utility,video` 缺 `compute`）；设为 `compute,utility,video`（或 `all`）并重建容器（`utility` 保留 NVML 监控，仅 `video` 会丢失 NVML）。 |
| 容器内 FFmpeg 的 `-encoders` 没有 `*_vaapi`/`*_qsv`/`*_nvenc` | 挂载的 FFmpeg 构建不含对应编码器；换用含该编码器的 FFmpeg 后重新扫描/分配；应用不会自动补齐。 |
| 编码器在 FFmpeg 中存在，但任务仍走软件编码 | 预设没有选择对应硬件编码器，或功能分配指向了另一个 FFmpeg；检查预设、任务命令行和任务日志。 |
| 监控页 GPU 不可用，或监控可用但编码失败 | 两者依赖不同：监控需要 `/sys`/DRM/NVML 等，编码需要设备透传 + FFmpeg 编码器 + 预设选择；按上表分别检查，不能互相推断。 |

> 实际可用性取决于宿主设备、驱动、容器运行时、FFmpeg 构建与预设选择；请以宿主 `ffmpeg -encoders`、容器内检查结果与任务日志为准。

## 快速开始

1. 安装 FFmpeg 并确认 `ffmpeg -version` 可用（Unix 确保可执行）；打开「设置 → FFmpeg 版本管理」确认自动发现的目录，
   如有自定义构建可添加目录，并按需为各功能分配版本。
2. 启动程序：

   ```bash
   ./ffmpegfreeui-rs
   ./ffmpegfreeui-rs --data-dir ./data   # 指定数据目录
   ./ffmpegfreeui-rs --help              # 查看全部启动选项
   ```

3. 在「准备文件」页加入输入文件，选择或调整预设参数，然后加入编码队列开始编码；也可以把文件直接拖到编码队列页，
   按当前预设新建并开始任务。

### 数据目录与设置

默认数据目录是可执行文件同目录下的 `data/`，其中保存 `Settings.json`、`QueueTasks.json`（及其备份）、`QualityPage.json`（质量评测页配置、结果与逐帧曲线）、预设目录、日志缓存与运行时临时文件；
可用 `--data-dir` 指定其他目录。程序采用便携式文件管理，运行时的临时文件、缓存与日志都写入数据目录。
备份或迁移整个数据目录即可同时保留设置、预设、队列与质量评测页记录。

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

生成 WASM 需要 `wasm32-unknown-unknown` 目标与构建脚本要求的 `wasm-bindgen` CLI（版本以构建脚本与 `Cargo.lock` 校验为准）；
`scripts/web-e2e.sh` 的浏览器测试才使用 Node 与 Playwright。容器构建使用 `compose.yaml + compose.build.yaml`，见上文
「从源码构建容器镜像」。

> 仓库内的构建脚本以类 Unix shell 为前提；Windows 原生环境请使用等价的 `cargo` 命令，或直接使用 CI 与 Release 产物。
> 环境依赖与开发约定见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 文档与反馈

- 已知限制：[docs/KNOWN-LIMITATIONS.md](docs/KNOWN-LIMITATIONS.md)
- 容器部署、GPU 透传、反向代理与备份升级：[docs/DOCKER.md](docs/DOCKER.md)
- 功能矩阵与平台差异：[docs/FEATURE-MATRIX.md](docs/FEATURE-MATRIX.md)
- 安全模型与漏洞报告：[SECURITY.md](SECURITY.md)
- 开发环境与提交流程：[CONTRIBUTING.md](CONTRIBUTING.md)
- Bug 与功能建议：[Issue 模板](https://github.com/NagatoAsa/ffmpegfreeui-rs/issues/new/choose)
- 使用问题与参数交流：[Discussions](https://github.com/NagatoAsa/ffmpegfreeui-rs/discussions)
- 社区行为准则：[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## 许可与第三方

本项目代码以 **MIT** 许可发布，见 [LICENSE](LICENSE)。

第三方依赖、参考项目与字体的许可见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。
运行时使用的 FFmpeg 是独立程序，其许可（可能为 LGPL 或 GPL 等）由你安装的构建决定。
