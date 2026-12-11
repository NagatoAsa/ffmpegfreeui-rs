# 参与 FreeFUI 开发

感谢关注 FreeFUI。本项目是 FFmpegFreeUI（3FUI）的**跨平台重实现**，
不是原项目的官方分支；界面语言为简体中文，目标平台为 Linux / Windows / macOS
（Linux 为主要开发与实机验证平台，Windows 为一等支持目标，macOS 为实验性支持、构建未签名）。

- **不直接使用原项目代码，也不使用原项目 LakeUI 架构**；参考行为/交互可以，复制代码/资源不可以。
- 项目范围：核心转码、编码队列、集成工具、媒体信息、性能监控、设置与主题。
- 非目标：Agent、插件系统、社区功能、在线更新器。

## 行为准则

参与讨论、提交 Issue/PR 即表示同意遵守 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。

## 环境要求

- Rust stable（`rustup` 或系统工具链均可）。
- Linux 构建需要常见的 X11/Wayland/OpenGL 开发包，例如 Debian/Ubuntu：

  ```bash
  sudo apt install libxkbcommon-dev libwayland-dev libx11-xcb-dev \
    libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libxrandr-dev libxi-dev libgl1-mesa-dev libegl1-mesa-dev pkg-config
  ```

- 运行需要用户自行安装 `ffmpeg` / `ffprobe`（可选 `ffplay`）。本项目不捆绑 FFmpeg。
- Windows 需要 MSVC 工具链；macOS 需要 Xcode Command Line Tools。

仓库自带 `scripts/cargo.sh` 包装脚本，会按本机环境选择工具链与链接器；直接 `cargo` 也可。

## 构建与测试

```bash
scripts/cargo.sh build                 # debug 构建
scripts/cargo.sh build --release -p freefui-app
scripts/test.sh                        # fmt --check + clippy -D warnings + 全 workspace 测试
scripts/test.sh --quick                # 跳过 clippy
scripts/e2e.sh                         # 无窗口端到端自检（需要真实 ffmpeg）
scripts/screenshot.sh --list           # 查看可截图的页面
scripts/screenshot.sh --all artifacts/screenshots
```

提交前至少运行 `scripts/test.sh`。涉及 UI 或编码参数的改动，建议再跑 `scripts/e2e.sh`。

## 开发约定

- **语言**：用户可见文案使用简体中文；代码注释可使用中文。
- **并发模型**：不使用 async runtime；后台任务使用线程 + channel，UI 线程只做渲染/读取快照。
- **命令生成**：尽量保持纯函数、可单测；不要绕过 `freefui-core` 的命令规划直接拼 ffmpeg 参数。
- **兼容性**：与 3FUI 对齐时只参考其行为与参数语义，不复制源码；LakeUI 不在跟进范围。
- **测试**：修复 bug 先写回归测试；新增功能补相应单测/集成测试（必要时用假 ffmpeg 脚本）。
- **格式**：`cargo fmt`；`clippy -D warnings` 必须为 0。
- **隐私**：提交日志、截图、测试素材前删除本机路径、用户名、文件名等隐私信息；UI 截图请使用中性数据目录。
- **体积**：不要提交 `target/`、构建产物、密钥或大体积媒体文件。

## Issue 与 PR 流程

1. **Bug / 功能建议**：使用仓库的 Issue 模板。可复现故障请附版本、系统、ffmpeg 版本与日志；
   使用问题请发 Discussions。
2. **大改动先讨论**：涉及命令生成、队列持久化、跨平台进程控制、公共 API 的改动，请先开 Issue 说明方案。
3. **PR**：
   - 从最新 `main` 切分支，一个 PR 只做一件事；
   - 填完 PR 模板中的验证项；
   - 关联对应 Issue（`Closes #123`）；
   - CI 必须全绿；
   - 维护者使用 squash merge。
4. **提交信息**：建议 `type(scope): 中文摘要`，例如 `fix(queue): 修复设置热重载后仍启动旧 ffmpeg`。
   `type` 可用 `feat` / `fix` / `docs` / `test` / `refactor` / `chore` / `ci`。

## 安全

不要在公开 Issue/PR 中披露安全漏洞。请按 [SECURITY.md](SECURITY.md) 私密报告。

## 维护者

发布流程、标签与 triage 约定见 [docs/MAINTAINING.md](docs/MAINTAINING.md)。
