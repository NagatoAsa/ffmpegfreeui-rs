# 安全策略

## 支持的版本

| 版本 | 支持状态 |
| --- | --- |
| 0.11.2（最新 Release） | ✅ 接收安全修复 |
| 0.11.1（旧版） | ✅ 接收安全修复 |
| 更早版本 | ❌ 请先升级到最新 Release |

## 报告安全问题

**请不要在公开 Issue、Discussions 或 PR 中披露漏洞细节。**

优先使用 GitHub 的私密漏洞报告：

<https://github.com/NagatoAsa/ffmpegfreeui-rs/security/advisories/new>

如果无法使用 GitHub，可发送邮件至 **NagatoSashi@outlook.com**，标题以 `[ffmpegfreeui-rs Security]` 开头，
并尽量包含：

- 受影响版本 / commit；
- 平台与运行方式（桌面版或浏览器 WebUI / 容器）；
- 复现步骤或最小示例；
- 影响范围与可能的利用方式；
- 是否已在公开渠道披露。

## 处理方式

- 维护者会在方便时尽快确认并评估；本项目为个人维护，无法承诺固定 SLA。
- 修复发布前，请给维护者合理的协调时间，不要提前公开细节。
- 确认的漏洞会在 Release notes 中说明（必要时附 CVE 或致谢）。

## 范围说明

- 本项目自身代码（`crates/`、`scripts/`、`.github/`、`Dockerfile`、`compose.yaml`、`docker/` 与浏览器界面资源）在范围内。
- **FFmpeg / ffprobe、显卡驱动、操作系统的漏洞**属于上游项目，请报告给对应项目；
  若 ffmpegfreeui-rs 的调用方式放大了风险，也欢迎一并告知。
- 本项目不捆绑 FFmpeg，不收集遥测数据，不包含在线更新器或远程控制功能。
- 浏览器 WebUI 是单用户、自托管的本地/可信网络服务，不是多租户或面向公网的产品；相应的安全边界见下。

## 浏览器 WebUI 与容器安全模型

### 部署边界

- **单用户**：只有一个登录密码，没有用户名、多用户、权限分组、MFA 或每用户隔离；不要把多个互不信任的用户放在同一实例上。
- **默认只监听回环地址**（`127.0.0.1:8080`）。compose 默认只把端口发布到宿主回环（镜像内 CMD 绑定 `0.0.0.0:8080` 供容器端口转发）；对局域网或公网提供服务前，请自行评估网络边界，并优先放在同机反向代理之后。
- **不内置 TLS**：请在同机反向代理终止 TLS；应用不负责证书管理。若反向代理改写 `Host`，请按下文配置 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`，并为会话 Cookie 启用 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1`。
- **默认强制密码**：未配置密码时 Web 服务拒绝启动（退出码非 0），没有默认密码；`--web-no-auth` 只允许绑定回环地址，仅用于本机直连调试。匿名模式仍要求 CSRF 与 Origin 校验，但不校验密码。
- **读接口没有速率限制**：登录有失败限速（每个对端 IP 5 分钟内失败达到上限后临时拒绝，并返回 `Retry-After`）；其它读取接口不设限速。暴露到不可信网络时，建议在反向代理增加访问控制与限速。
- **单实例互斥**：同一数据目录由文件锁保护；桌面版与浏览器版不能同时使用同一数据目录。切换前先停止另一方，避免并发写入设置、队列与预设。

### 认证、密码与审计

- 密码来源优先使用 `FFMPEGFREEUI_RS_WEB_PASSWORD_FILE`，其次 `FFMPEGFREEUI_RS_WEB_PASSWORD`；密码文件只去除末尾换行。**不要把真实密码提交到版本库、写入 `Dockerfile`/镜像或公开日志**；`compose.yaml` 默认留空，本地填入后不要提交；生产推荐密码文件/secret。来自版本库、镜像、日志或命令历史的密码都应视为已泄露，请改用密码文件或编排系统的 secret 机制。
- 认证文件位于数据目录的 `web-auth.json`（Unix 权限 0600），仅保存 Argon2id PHC 哈希，不保存明文。密码来源变化或哈希不匹配时会在启动时重哈希并原子覆盖；文件损坏时按固定策略重建并写入审计事件，不会静默跳过认证。新进程的内存会话表为空，旧会话不会恢复。
- 会话只保存在服务内存中，Cookie 名称为 `ffmpegfreeui_session`，属性为 `HttpOnly; SameSite=Strict; Path=/; Max-Age=604800`（7 天）；仅在 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1` 时追加 `Secure`。会话 ID 与 CSRF 令牌均为高熵随机值；服务重启后需要重新登录。
- 登录/登出只影响当前浏览器会话：登出不停止服务或队列，也不结束其他浏览器的会话；关闭标签页不会停止服务端任务。需要停止服务时，请在容器/宿主机或进程管理器执行（例如 `docker compose down`）。
- 审计日志为 `<数据目录>/Logs/web-audit.log`（JSONL），记录登录成功/失败、登出、启动/关闭、密码变更/损坏恢复与登录限速锁定；不记录密码、密码哈希、Cookie、会话 ID、CSRF 令牌或请求体。审计不逐项覆盖所有业务操作。
- 浏览器版不把密码写入浏览器存储；密码只存在于当前页面内存与服务端校验路径中。浏览器版 UI 偏好（主题、缩放、字体、动画）保存在 localStorage，不包含密码或会话。

### CSRF、Origin 与反向代理

- 所有非安全方法（POST/PUT/PATCH/DELETE 等）都要求携带与当前会话绑定的 `X-CSRF-Token`；CSRF 校验失败返回 403。GET/HEAD/OPTIONS 不要求 CSRF，但受会话认证保护（登录、静态资源与健康检查除外）。
- 带 `Origin` 的请求必须匹配：完整 Origin 精确出现在 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`（逗号分隔）中，或其主机与端口与请求 `Host` 一致（按 `http`/`https` 默认端口比较）。`null`、`file:`、带路径/用户信息/空白的 Origin 一律拒绝。缺失 `Origin` 时由 CSRF 令牌把关。
- **不读取、不信任任何 `X-Forwarded-*` 转发头**。反向代理必须保留原始 `Host`；如果浏览器访问的 Origin 与代理转发到应用的 Host 不一致，请把完整 Origin 加入 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`，否则写请求会返回 `origin_not_allowed`。登录限速按应用看到的对端 IP 计算；反代如需保留真实客户端 IP，请自行配置可信代理，不要依赖本应用读取转发头。
- 推荐配置：应用仅绑定回环；反向代理负责 TLS；设置 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1`；仅在代理改写 Host 时设置 `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`（精确列出域名，不要使用通配符）。

### 内容安全策略（CSP）与浏览器边界

- 响应头使用以下策略（无裸 `'unsafe-eval'`、无内联脚本、无第三方来源）：

  `default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'`

- `'wasm-unsafe-eval'` 是 WebAssembly 编译/实例化所必需；它允许页面编译任意 wasm 字节，但脚本来源仍限于同源，且没有 `'unsafe-eval'`。不要把策略放宽为 `'unsafe-eval'` 或加入第三方脚本源。`style-src 'unsafe-inline'` 仅用于入口页面的内联样式，不用于脚本。
- 浏览器界面从同源内容哈希路径加载 JS/WASM，静态资源使用不可变缓存；入口页无内联脚本、无 `on*` 事件属性、无外部 URL 资源。生产构建不包含 e2e 测试钩子；e2e 钩子仅在单独构建中启用。
- 同时发送 `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`，WASM 以 `application/wasm` 提供，预压缩资源按 `Accept-Encoding` 协商。
- 浏览器界面由 Canvas 绘制；DOM 中没有表单/按钮/标题/地标语义，辅助技术、密码管理器与部分扩展无法可靠读取控件或自动填充。键盘 Tab/方向键/Enter 可用，但真实屏幕阅读器、真实中文输入法与真实密码管理器未验证。登录密码输入为掩码；界面不写入浏览器存储。

### 文件、媒体与宿主 FFmpeg

- 浏览器版只通过服务端 API 访问配置的**媒体根**：文件列表、流探测、预览、编码输入与输出、下载与媒体播放均受媒体根校验；路径穿越、符号链接逃逸与越界访问会被拒绝。没有上传、系统级拖放或新建目录接口。
- 下载与媒体播放受会话认证保护；输出与日志/预设导出也只在登录后经同源 API 提供。不要把无关的敏感目录挂载为媒体根。
- FFmpeg/ffprobe/ffplay 由服务端配置与执行，具备服务进程的权限；用户可提交预设与自定义参数。请只挂载可信的 FFmpeg 构建，并让容器以非 root 用户运行；不要在容器中挂载宿主 SSH 密钥、`docker.sock`、凭据目录或无关敏感路径。
- 「检查其他 VMAF 模型」与质量评测都在服务端 FFmpeg 上运行；无 FFmpeg 时返回明确不可用错误，无 libvmaf 时显示服务端扫描/检查错误或空结果。这些是宿主能力限制，不是浏览器绕过安全边界。
- 队列、设置与预设的数据格式兼容性与迁移说明见对应 Release 公告；升级或降级前请备份整个数据目录。队列日志只保存在服务内存中，重启后为空；原先运行中的任务在重启后判为已停止（不自动重启），等待中的任务保留为未处理且启动时不自动开始。

### 容器镜像

- 运行时只包含 Web 服务、浏览器界面资源、CA 证书、`tini` 与 `util-linux`（`setpriv`）；**不包含 FFmpeg/ffprobe/ffplay、Node.js、X11、wgpu 或桌面依赖**。镜像内没有 FFmpeg 回退路径，必须由宿主机挂载。
- 默认以非 root 用户（UID/GID 1000）运行；入口在启动时真实写入探测 `/data` 是否可写，失败即非 0 退出。`compose.yaml` 默认 `user: "1000:1000"`；宿主 UID/GID 非 1000 时按 [DOCKER.md](docs/DOCKER.md) 修改 `user` 或目录属主。只有显式以 root 启动时才读取 `PUID`/`PGID`、校验后 `chown` 数据目录并降权执行；先运行 `id -u`/`id -g`，再在 compose 中按需填入 PUID/PGID（默认以注释示例提供）；root 留空回退 1000/1000，非 root 设置只告警并忽略。修改 YAML 密码需重建容器，仅修改挂载的密码文件可重启。`chown` 只作用于 `/data`，不会修改媒体卷或 FFmpeg 挂载的宿主机属主。
- 支持只读根文件系统：需为 `/data`、`/media` 保留可写卷，并为 `/tmp` 提供可写临时文件系统；`/data` 本身不能只读。
- 建议将密码放在 compose secret/密码文件中（权限 600），不要写入镜像层或提交到版本库；不要把容器运行时的镜像源配置、registry 认证、代理或 token 复制进 `Dockerfile`、`compose.yaml`、脚本、日志或镜像。镜像构建使用公共基础镜像与公开工具源，**不复制/依赖本地 Cargo 源配置或本地缓存**（依赖从标准 crates.io 解析，由 `Cargo.lock` 锁定）；如需在受限网络构建，请在本机 Docker/Podman 配置镜像源，仓库不硬编码具体镜像源、代理或凭据。CI 使用标准 GitHub 网络与公共源；可选 CI secret 只以名称引用，值不写入仓库、日志或构建产物。
- GHCR 是发布镜像的分发目标，不是镜像源；不要把本机 registry 登录凭据或私有源配置提供给 CI。镜像可见性、标签与 arm64 支持以仓库 Packages 与本 Release 页面为准。
- 本地自动化已覆盖（workspace 测试、fmt/clippy/wasm check、约束、真实 ffmpeg 共享抽样/VMAF 全量、verify-container self-test 均通过）；**容器由 CI container-smoke 验证**（当前候选未在本地复验 Podman/真实 Compose，不写成已实机验证）。逐项验证状态、平台边界与未实机项见 [功能矩阵](docs/FEATURE-MATRIX.md) 与 [已知限制](docs/KNOWN-LIMITATIONS.md)；显式 root + `PUID`/`PGID` 模式会以 `setpriv --clear-groups` 降权，补充组（如 `render`/`video`）不会保留；需要 GPU 透传时请优先使用非 root 用户模式，或自行保证设备权限。
- 容器运行时边界与验证状态见 [功能矩阵](docs/FEATURE-MATRIX.md) 与 [已知限制](docs/KNOWN-LIMITATIONS.md)；GHCR 推送/拉取与镜像可见性以仓库 Actions、Packages 与 Release 页面实际结果为准。

### 浏览器与容器相关的已知限制

- 浏览器版以桌面宽度为主：375px 宽度下主内容与顶栏操作不可用；768px 下复制路径按钮与表格右侧列仍可能被裁切；不支持手机/窄屏布局。
- Chromium v0.11.2 Web e2e（8 套件）与 prod-smoke 已通过；公开截图 109 张重拍并通过 verify-screenshots；容器由 CI container-smoke 验证（当前候选未在本地复验 Podman/真实 Compose）。Firefox/移动/显示/WebGL/IME/高 DPI 等人工记录的验证状态见 [功能矩阵](docs/FEATURE-MATRIX.md) 与 [已知限制](docs/KNOWN-LIMITATIONS.md)。Safari/WebKit、真实操作系统中文输入法、真实屏幕阅读器、真实密码管理器、真机触摸/软键盘与 Chromium 真实高 DPI 尚未验证。
- 浏览器 WebUI 不提供调试播放器（已移除；桌面版保留）；不提供上传、系统级拖放、新建目录或回收站（失败输出仅彻底删除/不处理）；媒体文件只通过媒体根与服务端 API 访问。
- 单用户、无 MFA、无内置 TLS、无读接口限速与无逐操作审计是已知边界；对不可信网络暴露前请通过反向代理限制访问并启用 TLS。
