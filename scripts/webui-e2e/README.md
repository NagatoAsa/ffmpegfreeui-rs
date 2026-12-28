# WebUI 浏览器端到端测试

测试专用 Node 代码，仅由 `scripts/web-e2e.sh`（或手动启动服务后直接运行
`node run.js`）调用；不参与产品构建、运行时或容器镜像。依赖
`playwright-core@1.66.1` 与预装 Chromium，仓库不下载浏览器。

## 运行

```sh
cd scripts/webui-e2e && npm ci    # 安装测试依赖（不安装浏览器）
scripts/web-e2e.sh                # 构建 + e2e 阶段 + 生产 prod-smoke 阶段
scripts/web-e2e.sh --suites no-web-labels,prod-smoke --shots
scripts/web-e2e.sh --help
cd scripts/webui-e2e && npm run test:self   # 网络失败监听/过滤自测（真实 Chromium abort）
```

`web-e2e.sh` 负责：

1. `scripts/build-webui-wasm.sh --e2e --dist web/dist-e2e` 与
   `scripts/build-webui-wasm.sh --dist web/dist`、`cargo build --release --locked -p ffmpegfreeui-rs-web`；
2. 用宿主 FFmpeg fixture 生成短媒体（`clip.mp4` / `clip.webm` / `audio.ogg` / `invalid.mp4`）；
3. 以临时数据目录、空闲回环端口与测试密码启动 e2e 服务（`bwrap` 可用时把宿主 fixture
   挂到 `/opt/ffmpeg` 并遮蔽系统 ffmpeg/ffprobe/ffplay；`/opt` 的真实目录会被解析后
   挂载，因此 `/opt` 为符号链或真实目录的主机都能访问 `/opt/ffmpeg`），运行 e2e 套件；
4. 停掉 e2e 服务后，用独立数据目录与端口启动生产构建服务，运行 `prod-smoke`；
5. 清理临时目录（`--keep` 保留）；日志、结果 JSON、失败产物始终写入证据目录。

证据目录默认 `artifacts/web-e2e`，可用 `WEB_E2E_EVIDENCE_DIR` 指定。子目录：
`logs/`（构建/服务/运行/约束审计）、`results/`（每次运行的 JSON 汇总）、
`failures/`（失败截图与 state/console/API 转储）、`shots/`（`--shots` 截图）、
`work/`（临时 data/media/fixture；`--keep` 时保留）。

## 套件接口

`specs/*.spec.js` 导出：

```js
module.exports = {
  name: 'suite-name',
  phase: 'e2e',          // 或 'prod'（仅 prod-smoke）
  order: 100,            // 同一阶段内升序执行；login-session 固定 9000（最后）
  allowedConsoleErrors: [/status of 401\b/], // 可选的预期浏览器 console error
  allowedRequestFailures: [/api\/v1\/events.*ERR_ABORTED/], // 可选的预期 requestfailed
  async run(ctx) { ... },
};
```

`ctx` 提供：`page`/`context`/`browser`、`ui`（e2e state、锚点点击、稳定等待、
截图、通知/CSP 历史）、`api`（Cookie/CSRF 感知的 `/api/v1` 客户端）、
`check(name, cond, detail)`、`step(name)`、`shot(name)`、`config`、`baseUrl`、
`password`、`mediaDir`、`dataDir`、`ffmpegDir`、`repoRoot`、`runId`、
`banned`（禁用词扫描）、`constraints.run(args, label)`、`routes`。

运行器在每个套件结束时自动检查：页面无 Rust panic/启动错误层、e2e 钩子与阶段
一致、无未捕获页面错误、无 CSP violation、无未处理的 Promise rejection、无非预期
console error、无未预期的 `requestfailed` 网络失败、通知/最终 state 无禁用 Web 专属文案。禁用词与
`scripts/check-webui-constraints.py` 保持一致。

`requestfailed` 匹配文本为 `<METHOD> <URL> <RESOURCE_TYPE> <ERROR_TEXT>`；
`allowedRequestFailures` 支持 RegExp、子串或谓词函数 `(entry, text) => boolean`。
失败产物中的 `request-failures.json` 记录全部浏览器请求失败（含允许项），
便于核对 allowlist 是否过宽。

每个套件使用新的浏览器 context，但同一阶段共享同一个服务实例与数据目录；套件应
使用自己的唯一名称/数据，或在自身内清理。`login-session` 在末尾耗尽测试密码的登录
限速额度，因此固定最后运行；新增套件请使用小于 9000 的 `order`。

## 页面路由与媒体夹具

`helpers/routes.js` 的 `ROUTES` 列出全部可深链主页面与二级页面（`?page=<route>`），
并给出浏览器标签页标题（二级页面使用父页面标题）。页面扫描（`no-web-labels`）与
生产深链检查（`prod-smoke`）都遍历该列表。

WebUI 已移除调试播放器：`player` 不在 `ROUTES` 中；`?page=player` 会静默回退到
默认页（起始/队列），并由 `no-web-labels` 与 `prod-smoke` 分别断言无播放器 UI、
无 Web 专属提示。

测试媒体位于运行时的 `$MEDIA_DIR/in/`：`clip.mp4`（mpeg4 + aac，2 秒）、
`clip.webm`（VP8 + Opus，2 秒）、`audio.ogg`（Opus，2 秒）与 `invalid.mp4`
（非媒体文本）；`$MEDIA_DIR/out/` 用于输出。`helpers/api.js` 的
`ensureFfmpegConfigured` 将 `FFMPEG_DIR` 分配到 7 个 Web 功能（不含已移除的
调试播放器），`enqueuePendingTask`
用内置预设（改成宿主通用的 mpeg4/.mp4）与 `clip.mp4` 入队一个不自动开始的任务。

## 常用辅助

- `helpers/flows.js`：`waitForLoginPage`、`loginViaUi`、`logoutViaUi`；
- `helpers/ui.js`：`waitForState`/`waitForControl`（轮询状态与锚点，不用固定长
  sleep）、`clickControl`、`typeIntoControl`、`bootHealth`、`observedNotices`、
  `cspViolations`、`rejections`、`shot`；
- `helpers/api.js`：`ApiClient`、`waitForHealth`、`ensureFfmpegConfigured`、
  `nextBuiltinPreset`、`enqueuePendingTask`；
- `helpers/constraints.js`：运行 `scripts/check-webui-constraints.py` 并把完整输出
  写入 `logs/`。
- `helpers/network.js`：`watchRequestFailures`/`unexpectedRequestFailures`；
  `self-test.js`（`npm run test:self`）用真实 Chromium 故意 abort 一个请求，验证
  监听、默认判失败与 allowlist 过滤。
