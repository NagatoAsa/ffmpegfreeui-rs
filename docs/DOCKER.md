# 容器部署（浏览器 WebUI）

本文说明如何用 Docker 或 Podman 部署 ffmpegfreeui-rs 的浏览器 WebUI。浏览器版由 `ffmpegfreeui-rs-web` 服务提供，
界面与桌面版复用同一套 Rust/egui 代码（WebAssembly 运行）；所有数据与操作经同源服务端 API。桌面版继续独立提供，
两者共用数据目录格式。镜像不包含 FFmpeg、Node.js 或 X11/wgpu 依赖，必须挂载宿主机 FFmpeg。

本文是长期部署说明，不记录版本号、发布状态或一次性验证结论；这些信息见
[功能矩阵](FEATURE-MATRIX.md) 与 [已知限制](KNOWN-LIMITATIONS.md)。

## 1. 前置条件

- Linux 主机；Docker 与 Docker Compose（或兼容的 Podman Compose）。建议在支持容器用户命名空间的环境运行。
- 宿主机准备一份可执行的 **FFmpeg**（`ffmpeg` 与 `ffprobe`）。镜像不包含 FFmpeg，也没有内置回退；
  建议使用与镜像同架构（amd64/arm64）的静态构建，并让容器用户可读取、执行。动态构建需要同时挂载其依赖库。
  Unix 上请确认权限：`chmod +x /path/to/ffmpeg/ffmpeg /path/to/ffmpeg/ffprobe`（Windows 宿主无 chmod）。
- WebUI 的 FFmpeg 功能表为 **7 项**：主要编码任务、媒体信息、合并、混流、抽流、质量评测、比特率可视化
  （不包含调试播放器；服务端/内部枚举仍保留第 8 项以兼容旧配置，WebUI 不显示；WebUI 的调试播放器已移除，桌面版保留）。
- 一个可写的数据目录（默认 `./data` → `/data`：设置、预设、队列、质量页、认证、锁、日志）与媒体根（默认 `./media` → `/media`）。
- 若需 VMAF 与「检查其他 VMAF 模型」，宿主 FFmpeg 需含 **libvmaf** 与相应模型；否则页面显示服务端能力错误或空结果。

## 2. 部署方式与 compose 文件

仓库提供两个 compose 文件：

| 文件 | 用途 |
| --- | --- |
| `compose.yaml` | 发布镜像版：默认直接拉取 `ghcr.io/nagatoasa/ffmpegfreeui-rs:<版本号>`；端口、密码、卷、`user` 均直接写在 YAML 中，不使用环境变量插值。 |
| `compose.build.yaml` | 源码构建 overlay：仅提供 `build:` 与本地镜像名，与 `compose.yaml` 叠加使用。 |

`compose.yaml` 默认值（可直接编辑）：

- 镜像：`ghcr.io/nagatoasa/ffmpegfreeui-rs:<版本号>`；镜像源只需修改这一行。
- 端口：`"127.0.0.1:8080:8080"`（默认只绑定宿主回环；局域网/反向代理见 §5）。
- 密码：`FFMPEGFREEUI_RS_WEB_PASSWORD: ""`，**留空会拒绝启动，必须改为强密码**；没有默认密码。
- 卷：`./data:/data`、`./media:/media`、`./ffmpeg:/opt/ffmpeg:ro`；路径相对 `compose.yaml` 所在目录。
- 用户：`user: "1000:1000"`（非 root）；是否调整见 §3。
- 重启/停止：`restart: unless-stopped`、`stop_grace_period: 20s`；镜像以 `tini` 作为唯一 init。

**均为直接编辑 YAML，不需要先 `export` 环境变量。** 在仓库根目录（包含 `compose.yaml`）准备目录与宿主 FFmpeg：

```sh
mkdir -p data media ffmpeg
cp /path/to/ffmpeg /path/to/ffprobe ./ffmpeg/
chmod +x ./ffmpeg/ffmpeg ./ffmpeg/ffprobe
```

### 2.1 发布镜像版（默认）

1. 编辑 `compose.yaml`：按实际需要修改 `image`、`ports`、`FFMPEGFREEUI_RS_WEB_PASSWORD`、`volumes`、`user`。
2. 拉取并启动：

   ```sh
   docker compose pull
   docker compose up -d
   ```

   也可以直接 `docker compose up -d`（首次会自动拉取镜像）。访问 `http://127.0.0.1:8080`，用配置的密码登录。

3. 首次登录后进入「设置 → FFmpeg 版本管理」，在容器内路径输入 `/opt/ffmpeg` 并「添加并扫描」，为
   **7 个功能**（主要编码任务、媒体信息、合并、混流、抽流、质量评测、比特率可视化）分配版本并保存。
4. 在「准备文件」「编码队列」等页面使用 `/media` 下的媒体；输出位于媒体根内时可在浏览器中下载。
5. 未挂载或未分配 FFmpeg 时，页面显示未配置/不可用与中文原因，队列任务以失败记录并写明无法启动进程；
   工具/探针能力返回服务端错误；服务本身不崩溃、不重启。

### 2.2 源码构建版

仍先编辑 `compose.yaml` 的端口、密码、卷、`user`；源码构建 overlay 不需要修改：

```sh
docker compose -f compose.yaml -f compose.build.yaml up -d --build
```

该方式需要仓库根目录的 `Dockerfile` 与源码；构建不需要 Node。`compose.build.yaml` 将镜像覆盖为本机构建的
`ffmpegfreeui-rs:local`；端口、密码、卷、用户等仍来自 `compose.yaml`。受限网络的构建源/代理配置在本机容器运行时，
不要把凭据写入仓库、compose 或日志。

## 3. 挂载、UID/GID 与 PUID/PGID

### 卷

| 挂载 | 容器内 | 说明 |
| --- | --- | --- |
| 数据目录 | `/data` | 设置、预设、队列、质量页配置/结果/曲线、`web-auth.json`、锁、日志；必须对容器用户可写 |
| 媒体根 | `/media` | 输入与输出；容器只检查媒体根权限，不会 `chown` 该卷 |
| FFmpeg 目录 | `/opt/ffmpeg:ro` | 宿主机 FFmpeg 构建；建议只读；在「FFmpeg 版本管理」中登记后使用 |

`./data` 与 `./media` 建议先由宿主用户创建；悬空目录或只读目录会导致失败。`/data` 必须可写；`/media` 与
`/opt/ffmpeg` 的属主由宿主负责，容器不会自动修改。宿主 FFmpeg 需可读取、可执行（见 §1 的 `chmod +x`）。

### 默认非 root（UID/GID 1000）

镜像默认 `USER 1000:1000`，`compose.yaml` 默认 `user: "1000:1000"`。入口在启动时真实写入探测 `/data` 是否可写；
不可写则非 0 退出并提示。

- **宿主用户也是 1000**: 直接使用默认值。
- **宿主用户不是 1000**：先运行 `id -u`、`id -g` 取得宿主 UID/GID，把 `compose.yaml` 的 `user` 改为
  `"<uid>:<gid>"`（例如 `user: "1001:1001"`）；并确保 `./data`、`./media`、`./ffmpeg` 对该用户可读写/可执行。
  只改 `user` 不会修改宿主目录属主。
- 若需要容器以 root 启动并修正数据目录属主，见下节 PUID/PGID；这属于显式 root 模式。

### 仅显式 root 启动时使用 PUID/PGID

如果必须以 root 启动容器（例如宿主数据目录属于其他用户），可让入口修正 `/data` 属主后降权。先运行 `id -u`、`id -g`
取得**宿主用户**的 UID/GID，然后编辑 `compose.yaml`：

```yaml
services:
  web:
    user: "0:0"
    environment:
      # 先运行 id -u / id -g，再填入宿主 UID/GID
      PUID: "1000"
      PGID: "1000"
```

`compose.yaml` 默认在 `environment` 内以注释给出 PUID/PGID 示例；取消对应注释或按上例添加到 `environment` 即可（不要同时写重复键）。
方式 A/B 的语义：

- **方式 A**：`user: "0:0"`，把 `PUID`/`PGID` 留空/缺省；入口回退 1000/1000，只修正 `/data` 后降权。
- **方式 B**：`user: "0:0"`，填入 `PUID`/`PGID`（宿主 `id -u`/`id -g`）；入口按该 UID/GID 修正 `/data` 并降权。

规则：

- `PUID`/`PGID` 仅在容器以 root 启动时生效；非 root 启动时设置它们只告警并忽略（进程仍为当前容器用户）。
- 必须在 `compose.yaml` 中直接提供十进制非 0 值；非法值或空值（root 模式留空除外）会非 0 退出。
- 入口只 `chown -R /data`，不会修改媒体卷或 FFmpeg 挂载的属主；失败会非 0 退出。
- 显式 root + `PUID`/`PGID` 使用 `setpriv --clear-groups` 降权，**不会保留 `group_add` 补充组**（如 `render`/`video`）。
  需要 GPU 设备组权限时优先使用默认非 root 模式并保留 `group_add`，或自行保证降权用户仍可访问设备（见 §6）。

## 4. 密码与首次登录

密码来源（二选一，**密码文件优先**）：

| 方式 | 配置 | 说明 |
| --- | --- | --- |
| YAML 内环境值 | 编辑 `compose.yaml` 的 `FFMPEGFREEUI_RS_WEB_PASSWORD` | 直接把留空值改为强密码；不要把密码提交到版本库 |
| 密码文件（推荐） | `FFMPEGFREEUI_RS_WEB_PASSWORD_FILE=/run/secrets/ffmpegfreeui_rs_web_password` | 文件内容即密码，只去除末尾换行；需要在 `compose.yaml` 中添加 `secrets` 与 `environment` 映射 |

默认 `compose.yaml` 的密码留空；**未配置密码时服务拒绝启动，没有默认密码**。不要将密码写进 `Dockerfile`、镜像、
仓库或公开日志。

密码文件方案：创建 `secrets/web_password.txt`（权限 600），在 `compose.yaml` 的 `web.environment` 增加
`FFMPEGFREEUI_RS_WEB_PASSWORD_FILE: /run/secrets/ffmpegfreeui_rs_web_password`，并在 `web` 服务添加 `secrets:`
引用，同时在文件顶部/底部添加对应的 `secrets:` 定义：

```yaml
services:
  web:
    environment:
      FFMPEGFREEUI_RS_WEB_PASSWORD_FILE: /run/secrets/ffmpegfreeui_rs_web_password
    secrets:
      - ffmpegfreeui_rs_web_password

secrets:
  ffmpegfreeui_rs_web_password:
    file: ./secrets/web_password.txt
```

- 认证数据保存在 `/data/web-auth.json`（仅 Argon2id PHC 哈希，Unix 权限 600）；服务启动时用配置密码校验，
  不匹配或文件损坏会重哈希并写入审计。
- 修改密码：更新 **YAML 内的 `FFMPEGFREEUI_RS_WEB_PASSWORD`** 后需重建容器以传入新值：
  `docker compose up -d --force-recreate`（或 `docker compose up -d`）；仅修改**挂载的密码文件**时
  `docker compose restart` 即可。重启/重建后旧会话失效，需要重新登录；密码哈希文件会按新密码更新。
- 忘记密码：没有后门；设置新密码并重启/重建即可（会重写 `web-auth.json`）：YAML 环境值方案用
  `docker compose up -d --force-recreate`，密码文件方案改后 `docker compose restart`。请确保修改的是实际挂载的
  密码文件或 compose 值。

## 5. 反向代理、TLS 与网络边界

**应用不内置 TLS、不支持多用户、默认只监听回环；`compose.yaml` 默认只把端口发布到宿主回环
（`127.0.0.1:8080:8080`；镜像内 CMD 绑定 `0.0.0.0:8080` 供容器端口转发）**。对外使用时推荐同机反向代理终止 TLS：

- 代理转发到 `127.0.0.1:8080`；只发布该端口给本机代理，不要把 8080 暴露到公网。
- **保留原始 `Host`**，例如 nginx 使用 `proxy_set_header Host $http_host;`。应用不读取 `X-Forwarded-*`，
  登录限速按应用看到的对端 IP 计算。
- TLS 在代理终止时设置 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1`，使会话 Cookie 带 `Secure`。在 `compose.yaml` 的
  `environment` 中增加：
  `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE: "1"`。
- 若浏览器访问的 Origin 与转发到应用的 `Host` 不同（代理改写了 Host），把完整 Origin 加入
  `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`（逗号分隔，精确匹配，例如 `https://<domain>`）。在 `compose.yaml` 的
  `environment` 中增加 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS: "https://<domain>"`。否则写请求会返回
  `origin_not_allowed`。
- SSE 长连接：关闭代理缓冲并适当延长读超时（如 nginx 的 `proxy_buffering off;`），登录限速与反代限流策略由部署方负责。
- `--web-no-auth` **只用于本机回环直连调试**；匿名会话仍要求 CSRF 与 Origin，且不允许绑定非回环地址。
  不要把它放在反向代理、局域网或容器对外端口之后；容器/compose 默认使用密码。
- 若通过局域网直连（不推荐），把 `ports` 左侧改为宿主地址（例如 `"0.0.0.0:8080:8080"`），并自行评估网络边界与 TLS。

Nginx 示例片段（路径/证书按实际替换）：

```nginx
server {
    listen 443 ssl http2;
    server_name <domain>;
    ssl_certificate     /etc/nginx/tls/fullchain.pem;
    ssl_certificate_key /etc/nginx/tls/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $http_host;
        proxy_buffering off;
        proxy_read_timeout 3600s;
    }
}
```

安全模型、CSRF/Origin 规则与已知边界见 [SECURITY.md](../SECURITY.md)。

## 6. GPU 与硬件编码透传（默认关闭）

`compose.yaml` 默认**不向容器透传 GPU，也没有自动 GPU 检测**。硬件编码、GPU 监控与设备透传取决于宿主设备、驱动、
容器运行时配置以及宿主 FFmpeg 构建。详细用户步骤见 README「Docker 中启用硬件编码（GPU 透传）」；本节补充部署细节与排查。

启用 **VAAPI/QSV/NVENC 硬件编码**需同时满足：

1. 设备/驱动已透传进容器（Intel/AMD 的 `/dev/dri`，或 NVIDIA 的容器运行时支持）；
2. 挂载到 `/opt/ffmpeg` 的宿主 FFmpeg 已编入对应编码器，并在 Web「FFmpeg 版本管理」登记/分配；
3. 预设明确选择对应硬件编码器（如 `h264_vaapi`、`hevc_qsv`、`h264_nvenc`），不会仅因设备存在而自动切换。

**GPU 监控（含 NVML）是独立链路**：另需宿主驱动/设备与 `utility` 能力（以及 `/sys`/DRM 等监控信息），不需要宿主 FFmpeg
编入编码器，也不需要预设选择硬件编码器；请与硬件编码分别检查。

### 6.1 编辑 compose 配置

`compose.yaml` 是精简的发布镜像版，不包含 GPU 分区；在 `services.web` 中按需添加以下配置（直接编辑 YAML，
不需要环境变量插值）：

- **Intel/AMD VAAPI/QSV**：添加 `devices:` 与 `group_add:`：

  ```yaml
  services:
    web:
      devices:
        - /dev/dri:/dev/dri
      group_add:
        - render
        - video
  ```

  `render`/`video` 是常见设备组名，实际组名以宿主 `getent group render video` 为准并确保容器用户属于这些组。
  AMD 通常使用 VAAPI；Intel 可使用 VAAPI 或 QSV，取决于宿主 FFmpeg 构建。

- **NVIDIA NVENC（编码）/ NVML（监控）**：宿主机安装并配置 nvidia-container-toolkit，在 `services.web.environment` 中
  设置 `NVIDIA_DRIVER_CAPABILITIES: compute,utility,video`（或 `all`），并添加 `gpus: all`：

  ```yaml
  services:
    web:
      environment:
        NVIDIA_DRIVER_CAPABILITIES: compute,utility,video
      gpus: all
  ```

  - `NVIDIA_DRIVER_CAPABILITIES` 未设置时默认只有 `utility,compute`，**缺少 NVENC 所需的 `video` 能力**；需要
    `compute`（CUDA/libcuda，NVENC 运行时依赖）、`utility`（NVML 监控）与 `video`（`libnvidia-encode.so.1`/`libnvcuvid`
    等编码库）。请使用 `compute,utility,video` 或 `all`；仅设 `video` 会丢失 NVML，仅设 `utility,video` 会缺 `compute`/CUDA，
    可能导致仍无法完成 NVENC；缺少 `video` 常见报错为 `Cannot load libnvidia-encode.so.1`。
  - `gpus: all` 需要支持该字段的 Docker Compose；旧版 Compose 可使用 `deploy.resources.reservations.devices`，或使用
    `docker run --gpus all` 等价方式。
  - 镜像内仍无 NVIDIA 驱动/工具或 FFmpeg；宿主 FFmpeg 只需编入 `nvenc`，并在「FFmpeg 版本管理」中分配。NVML 与编码
    驱动库由 NVIDIA Container Toolkit 按 `NVIDIA_DRIVER_CAPABILITIES` 从宿主驱动注入，**不是**宿主 FFmpeg 目录的一部分。

- **GPU 监控（可选）**：容器默认有 `/proc`；需要 GPU/驱动监控信息时，把 `- /sys:/sys:ro` 追加到 `web.volumes`
  （与现有 `volumes:` 合并，不重复键）。没有 `/sys`、DRM 或 NVML 时，监控页可能显示不可用；**监控不可用不等于编码不可用**，
  反之亦然。
- 修改 Compose 后需要重建容器（`up -d` 通常自动重建；必要时显式重建）：

  ```sh
  docker compose up -d
  docker compose up -d --force-recreate   # 如仍沿用旧配置
  ```

  显式 root 启动（`user: "0:0"`）且使用 `PUID`/`PGID` 降权时，入口会 `setpriv --clear-groups`，**不会保留 `group_add`
  补充组**；GPU 透传应优先使用默认非 root 模式，或自行保证降权用户仍能访问设备（见 §3）。

### 6.2 检查

1. **宿主检查**：

   ```sh
   ls -l /dev/dri                     # Intel/AMD
   ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'
   nvidia-smi                         # NVIDIA；确认驱动正常
   ```

   确认宿主 FFmpeg 编入目标编码器；容器不会补装编码器。

2. **容器检查**：

   ```sh
   docker compose exec web ls -l /dev/dri
   docker compose exec web /opt/ffmpeg/ffmpeg -hide_banner -encoders | grep -E 'vaapi|qsv|nvenc'
   ```

   Intel/AMD 应能看到设备与设备组；NVIDIA 可确认 `gpus: all`、`NVIDIA_DRIVER_CAPABILITIES`（应为
   `compute,utility,video` 或 `all`）与挂载 FFmpeg 的编码器列表。若 `-encoders` 为空/缺少目标编码器，先换用正确 FFmpeg
   构建，而不是修改 Web 或镜像；NVIDIA 还需用真实编码确认 `libcuda`/`libnvidia-encode` 等运行时库可加载
   （`-encoders` 只证明编译支持）。
3. **Web 检查**：在「设置 → FFmpeg 版本管理」确认 `/opt/ffmpeg` 已添加并分配给主要编码任务等功能；在预设中选择对应
   硬件编码器，运行编码器基准测试或一条真实编码任务，在队列任务日志中确认编码器初始化与所选编码器。监控页只显示
   设备/驱动状态，不能替代编码器检查。
4. **监控检查**：挂载 `/sys:/sys:ro` 后查看监控页；容器无 DRM/NVML 或宿主不允许读取时可能不可用。监控与硬件编码是
   两条独立链路。

### 6.3 常见失败

| 现象 | 可能原因与处理 |
| --- | --- |
| 容器内没有 `/dev/dri`，或无法创建 VAAPI/QSV 设备 | 未添加 `devices:`、修改后未重建，或宿主 `/dev/dri` 不存在；检查宿主设备与驱动，确认 FFmpeg 支持 vaapi/qsv。 |
| `/dev/dri/renderD128` 权限不足 | 未加入 `render`/`video` 组，或 root + `PUID`/`PGID` 清空了补充组；优先默认非 root 并保留 `group_add`，或调整设备权限。 |
| NVIDIA 报缺少 `libcuda.so`、找不到 NVENC 设备 | nvidia-container-toolkit/运行时未配置好、未设置 `gpus: all`，或 `NVIDIA_DRIVER_CAPABILITIES` 缺少 `compute`（CUDA/libcuda）；确认宿主 `nvidia-smi` 正常并用 `compute,utility,video`（或 `all`）重建容器。镜像不提供 NVIDIA 驱动。 |
| NVIDIA 报 `Cannot load libnvidia-encode.so.1`、`libnvcuvid` 缺失或找不到 NVENC 设备 | `NVIDIA_DRIVER_CAPABILITIES` 未设置或缺少 `video`/`compute`（默认只有 `utility,compute` 缺 `video`；仅 `utility,video` 缺 `compute`）；设为 `compute,utility,video`（或 `all`）并重建容器；`utility` 保留 NVML 监控，仅设 `video` 会丢失 NVML。 |
| 容器内 FFmpeg 的 `-encoders` 没有 `*_vaapi`/`*_qsv`/`*_nvenc` | 挂载的 FFmpeg 构建不含对应编码器；换用对应构建，重新在 Web 扫描与分配。 |
| 编码器存在但任务仍走软件编码 | 预设仍选择软件编码器，或功能分配指向了另一个 FFmpeg；检查预设、任务命令行与日志。 |
| 监控页 GPU 不可用，但编码仍成功 | 缺少 `/sys`、DRM 或 NVML 信息；监控依赖项与编码器不同，按各自链路检查。 |
| 显式 root 启动后设备组失效 | `PUID`/`PGID` 降权清空补充组；改用默认非 root 模式，或保证目标用户可访问设备。 |

如宿主 FFmpeg 不含对应硬件编码器，页面/任务会明确报错。以上步骤应结合宿主 `ffmpeg -encoders`、容器内检查与任务日志逐项检查。

## 7. 只读根文件系统

`compose.yaml` 默认不是只读根；可在 `services.web` 中增加：

```yaml
services:
  web:
    read_only: true
    tmpfs:
      - /tmp
```

或使用 `docker run --read-only --tmpfs /tmp ...`。只读根下仍需为 `/data` 与 `/media` 提供可写卷，并为 `/tmp` 提供可写
临时文件系统；`/data` 本身不能只读（会尝试写入并在入口/运行时失败）。

## 8. 数据、备份、升级与互斥

- 数据目录：`Settings.json`、`Preset_v6/`（User、Community 预设；内置预设在程序内）、`QueueTasks.json`（队列 v3 格式及
  备份）、`QualityPage.json`（质量评测页配置、结果与逐帧曲线，与桌面版共用 v4 格式）、`web-auth.json`、`Logs/`、锁文件等。
  设置与用户预设会在重启后保留；队列与质量评测页文件格式与桌面版相同。
- **队列日志只保存在服务内存中**，重启后为空；原先运行中的任务在服务停止/重启后判为已停止（不自动重启）；等待中的
  任务保留为未处理，启动时不会自动开始。`restart: unless-stopped` 只重启容器，不会恢复旧任务。
- **数据目录互斥**：同一个 `/data` 不能同时被桌面版和浏览器版（或两个 Web 实例）使用，数据目录锁会阻止并报错；切换前
  请先停止另一方。不要把同一数据目录同时挂给桌面版与容器。
- **备份**：停止服务（`docker compose down`，等待优雅停止）后复制整个 `./data`；锁文件不必备份；媒体按宿主策略备份。
  恢复时保持属主为容器用户。
- **升级**：`docker compose down` → 备份 `./data` → 更新镜像（或源码与重建）→ `docker compose up -d`；设置、预设与队列
  保留；原先运行中的任务判为已停止（不自动重启），等待中的任务保留为未处理但启动时不自动开始，日志为空。跨版本兼容性
  与迁移说明见对应 Release 公告。WebUI 与服务端随镜像/构建一并升级，不保证与旧版本服务端混用（旧响应按协议错误处理）；
  质量评测页格式为 v4，降级前请备份，旧版读取更高版本会保留原文件并暂停自动保存。
- **FFmpeg 升级**：替换宿主 FFmpeg 目录后在「FFmpeg 版本管理」重新扫描/分配，能力与 VMAF 模型会重新探测；无需重建镜像。
  替换后仍请确认 `ffmpeg`/`ffprobe` 可执行（`chmod +x`）并保持容器用户可读/可执行。
- **停止语义**：`SIGTERM`/`SIGINT` 触发停收、关闭队列与 SSE、保存队列、Detach、释放数据目录锁，退出码 0；
  `stop_grace_period: 20s`。强制杀死（`SIGKILL`/`docker kill`）可能丢失最后一次保存；锁随进程退出释放（锁文件保留），
  重启时以恢复流程为准。

## 9. 健康检查与版本

- 镜像配置 `HEALTHCHECK`：每 30 秒执行 `/usr/local/bin/ffmpegfreeui-rs-web --health-check http://127.0.0.1:8080/healthz`
  （5 秒超时、10 秒启动宽限、3 次重试）。也可手动执行：

  ```sh
  docker compose exec web /usr/local/bin/ffmpegfreeui-rs-web --health-check http://127.0.0.1:8080/healthz
  ```

- `--version` 输出 `ffmpegfreeui-rs-web <版本>`；`/healthz` 返回服务状态与版本（不泄露路径/凭据）。
- 使用 **Podman** 构建时，默认 OCI 镜像格式会忽略 `HEALTHCHECK`；请加 `--format=docker`（`podman build --format=docker ...`）
  以保留镜像健康检查配置。Compose 文件中的 `healthcheck` 也可作为替代。

## 10. 网络、镜像源与凭据

- 本仓库的 `Dockerfile`、`compose.yaml`、`compose.build.yaml`、脚本与 CI **不硬编码具体镜像源、代理或凭据**，也
  **不复制/依赖本地 Cargo 源配置或本地缓存**（公开仓库不含本地构建缓存，例如 `.cargo`）。依赖从标准 crates.io 解析并由 `Cargo.lock` 锁定；
  wasm-bindgen 从官方发布包安装。基础镜像与依赖下载由构建环境的 Docker/Podman 配置或 CI 网络决定。
- **发布镜像版的镜像源**：只修改 `compose.yaml` 的 `image` 行，指向你的镜像站/镜像仓库；不要改其它服务字段，也不要把
  含认证的配置写入仓库。源码构建的源/代理请在宿主机容器运行时配置。
- 受限网络（例如中国大陆）建议在本机容器运行时配置镜像源/代理；不要把含认证信息的 `registries.conf`、`auth.json`、
  代理环境变量或 token 放进仓库、compose、Dockerfile、日志、截图或镜像。仓库不会自行切换到未授权镜像源。
- 本仓库、文档与构建日志不保存你的镜像源 URL/主机名、registry 认证、API key 或 token；构建或拉取失败时请记录**脱敏后**
  的错误（不要粘贴含凭据的配置或完整错误转储），并重试或交给 CI/用户环境处理。不要把失败写成成功。
- `docker build` 不需要 Node；Node 仅用于浏览器 e2e 测试。镜像与构建上下文不包含 e2e 测试依赖。
- 发布镜像地址为 `ghcr.io/nagatoasa/ffmpegfreeui-rs:<版本号>`；可见性、标签与 arm64 策略以 Release/Packages 页面为准。

## 11. 故障排查

| 现象 | 可能原因 | 处理 |
| --- | --- | --- |
| 启动失败，提示未配置 Web 密码 | `compose.yaml` 的 `FFMPEGFREEUI_RS_WEB_PASSWORD` 仍为空，或密码文件未配置/路径错误 | 在 `compose.yaml` 设置强密码，或配置密码文件与 `secrets`；容器默认不使用匿名模式 |
| 登录返回 401/`invalid_credentials` | 密码错误，或密码来源改动后未重启/重建（YAML 环境值需重建，密码文件需重启） | 核对密码来源；YAML 环境值用 `docker compose up -d --force-recreate`，密码文件改后 `docker compose restart`；查看 `/data/Logs/web-audit.log` |
| 登录返回 429 | 同一对端 IP 失败次数触发限速 | 等待 `Retry-After` 后重试；检查是否有脚本/攻击尝试 |
| 写请求 403 `origin_not_allowed` | 反向代理改写了 Host，或 Origin 未列入允许列表 | 保留原始 Host，或在 `compose.yaml` 的 `environment` 设置 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS` 为浏览器完整 Origin |
| 写请求 403 `csrf_failed` | 页面会话过期/CSRF 令牌不同步 | 刷新页面重新登录/获取令牌；确认代理没有改写 Cookie/Origin |
| 登录后掉回登录页 | 会话在服务重启后失效、Cookie `Secure` 与明文 HTTP 不匹配，或反代路径问题 | 重新登录；检查 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1` 是否仅在 HTTPS 下使用；保持 Host 一致 |
| 数据目录不可写 / 入口退出 | `/data` 属主或权限不对，或挂载为只读；宿主用户不是 1000 | 让宿主目录属于容器用户，或改 `compose.yaml` 的 `user` 为宿主 UID/GID；或显式 root + PUID/PGID 修正（只影响 `/data`） |
| 数据目录被占用/启动失败 | 桌面版或另一个 Web 实例正在使用同一 `/data` | 先停止另一方；不要共享同一数据目录 |
| FFmpeg 页显示未配置/不可用 | 未挂载 FFmpeg 或未在版本管理中登记/分配 7 个功能 | 挂载 `/opt/ffmpeg:ro`，添加 `/opt/ffmpeg` 并扫描/分配；确认 7 个功能（不含调试播放器） |
| 工具/探针报错 | 宿主 FFmpeg 缺组件/架构不符/动态库缺失 | 安装完整静态构建或随挂载提供依赖库；检查容器内可执行权限 |
| FFmpeg 权限不足 / Permission denied | 宿主 `ffmpeg`/`ffprobe` 缺少可执行位，或容器用户无读取/执行权限 | 对宿主文件执行 `chmod +x`；确认挂载目录与文件对容器用户可读/可执行 |
| VMAF 模型列表为空/检查报错 | 宿主 FFmpeg 无 libvmaf 或模型不可扫描 | 更换含 libvmaf 的 FFmpeg 构建；无 libvmaf 时显示服务端能力错误属预期，不是浏览器限制 |
| 队列任务失败 `spawn_failed` | 未挂载 FFmpeg 或路径/权限错误 | 按「FFmpeg 版本管理」完成配置并重新入队 |
| 构建/拉取失败 | 网络不可达、镜像源/认证问题、基础镜像标签变更 | 检查本机容器运行时镜像源/代理（不要写入仓库），查看脱敏错误；使用 CI/公开源或稍后重试 |
| Podman 健康状态不显示 | Podman 默认 OCI 格式忽略 `HEALTHCHECK` | 使用 `podman build --format=docker` 重建，或使用 compose `healthcheck` |
| 容器内任务在重启后仍在运行 | 预期不会自动续跑：运行中任务会判为已停止 | 重新入队；队列不会自动重启旧任务 |
| 无法使用 GPU / 硬件编码 | 未透传设备、驱动或组权限不足，宿主 FFmpeg 无对应编码器，预设未选硬件编码器，或 root+PUID 清空补充组 | 按 §6 与 README「Docker 中启用硬件编码」逐项检查设备、组、FFmpeg `-encoders`、预设与任务日志；优先非 root 模式 |

## 12. 更多限制与验证状态

- 浏览器/桌面平台差异、逐项验证状态与支持边界见 [功能矩阵](FEATURE-MATRIX.md) 与 [已知限制](KNOWN-LIMITATIONS.md)；
  安全边界见 [SECURITY.md](../SECURITY.md)。
- 本文不维护版本号、发布状态、一次性构建结果或验证结论；这些信息以 Release 页面、功能矩阵与仓库 Actions 为准。
- WebUI 与桌面版共用数据目录格式；同一数据目录不能同时被两者使用；升级/降级前请备份整个数据目录。队列日志仅内存、
  重启后为空；运行中任务重启后停止、等待中任务不自动开始。
