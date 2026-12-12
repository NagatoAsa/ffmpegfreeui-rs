# 安全策略

## 支持的版本

| 版本 | 支持状态 |
| --- | --- |
| 最新 Release（当前 0.10.x） | ✅ 接收安全修复 |
| 更早版本 | ❌ 请先升级到最新 Release |

## 报告安全问题

**请不要在公开 Issue、Discussions 或 PR 中披露漏洞细节。**

优先使用 GitHub 的私密漏洞报告：

<https://github.com/NagatoAsa/ffmpegfreeui-rs/security/advisories/new>

如果无法使用 GitHub，可发送邮件至 **NagatoSashi@outlook.com**，标题以 `[ffmpegfreeui-rs Security]` 开头，
并尽量包含：

- 受影响版本 / commit；
- 平台与运行方式；
- 复现步骤或最小示例；
- 影响范围与可能的利用方式；
- 是否已在公开渠道披露。

## 处理方式

- 维护者会在方便时尽快确认并评估；本项目为个人维护，无法承诺固定 SLA。
- 修复发布前，请给维护者合理的协调时间，不要提前公开细节。
- 确认的漏洞会在 Release notes 中说明（必要时附 CVE 或致谢）。

## 范围说明

- 本项目自身代码（`crates/`、`scripts/`、`.github/`）在范围内。
- **FFmpeg / ffprobe、显卡驱动、操作系统的漏洞**属于上游项目，请报告给对应项目；
  若 ffmpegfreeui-rs 的调用方式放大了风险，也欢迎一并告知。
- 本项目不捆绑 FFmpeg，不收集遥测数据，不包含在线更新器或远程控制功能。
