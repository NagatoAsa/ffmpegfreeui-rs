# 维护者手册

本文件面向有写权限的维护者，说明 triage、标签、发布与仓库设置。普通贡献者请看
[CONTRIBUTING.md](../CONTRIBUTING.md)。

## 1. Issue / PR 分流

1. 新 Issue 自动带 `needs-triage`；尽快确认是否属于项目范围。
2. 按影响范围加 `area:*`，按平台加 `os:*`；安全漏洞不在公开 Issue 讨论，引导到私密报告。
3. 信息不足时加 `needs-info`，说明需要补充的版本/日志/复现步骤；一段时间无回复可关闭并说明原因。
4. 重复 Issue 加 `duplicate` 并链接原 Issue；不打算实现的加 `wontfix` 并说明理由。
5. 适合新手的加 `good first issue`，并写清验收标准。
6. PR 需要 CI 全绿 + 至少一次维护者审查；合并使用 squash，合并后删除分支。

## 2. 标签约定

| 标签 | 用途 |
| --- | --- |
| `bug` / `enhancement` | 缺陷 / 功能建议 |
| `needs-triage` | 待维护者分类 |
| `needs-info` | 等待补充信息 |
| `duplicate` / `wontfix` / `invalid` | 关闭原因 |
| `good first issue` / `help wanted` | 欢迎外部贡献 |
| `documentation` / `dependencies` | 文档 / 依赖更新 |
| `area:encoder` | 编码器与命令生成 |
| `area:queue` | 编码队列与持久化 |
| `area:ui` | 界面、主题、交互 |
| `area:monitor` | 性能监控与 GPU 遥测 |
| `area:tools` | 集成工具 |
| `area:settings` | 设置与数据目录 |
| `area:build` | 构建、打包、发布、CI |
| `os:linux` / `os:windows` / `os:macos` | 平台 |
| `priority:high` / `priority:low` | 人工优先级（可选） |

## 3. 发布流程

1. 确认 `main` 干净、CI 全绿。
2. 版本升级：
   - `Cargo.toml` 的 `[workspace.package].version`
   - `crates/ui/src/pages/start.rs` 的 `CHANGELOG` 与版本断言
   - `README.md` 当前版本、验收基线、变更记录
   - `docs/TESTING.md`、`docs/FEATURE-MATRIX.md`
3. 验证：
   ```bash
   scripts/test.sh
   scripts/e2e.sh
   scripts/cargo.sh build --release -p freefui-app
   ./target/release/freefui --version
   ./target/release/freefui --self-test <临时目录>
   ```
4. 截图：使用中性数据目录（例如 `/tmp/freefui-public-data`，ffmpeg 用 `/usr/bin/ffmpeg`），
   按截图脚本/矩阵清单重拍深色与浅色截图，避免泄露个人路径；页面与张数以当次脚本输出为准。
5. 开发仓提交版本与文档，打 annotated tag：`git tag -a vX.Y.Z -m "FreeFUI vX.Y.Z ..."`。
6. 同步公开发布仓（维护者操作，细节见内部发布记录）：
   - 公开仓与开发仓的对象格式不同，不能直接推送开发仓；
   - 从干净工作树导出**脱敏副本**（排除 AGENTS/宪法等开发文档、内部计划/研究/规格/检查点/ledger、
     构建产物、开发工具等），在公开仓单独提交；
   - 在公开仓提交上打 `vX.Y.Z` annotated tag，先推 `main` 再推 tag，Release CI 才会构建；
   - 公开树**不包含**开发文档：`AGENTS.md`、`docs/DEVELOPMENT-CONSTITUTION.md`、内部评估报告/规格、
     检查点/进度记录均不进入公开树；公开树只保留面向用户/贡献者的文档（README、CONTRIBUTING、
     TESTING、MAINTAINING、FEATURE-MATRIX、LICENSE、SECURITY 等）。开发文档通过工作区或内部交接包传递。
7. 等待 GitHub Actions：
   - Release workflow 全部 job 必须全绿（版本校验、各平台构建、发布），生成各平台产物与校验文件；
     job/资产数以当次 workflow 输出为准；
   - CI 必须全绿（fmt / clippy / test + 跨目标 check）；
   - 下载 `linux-x86_64` 资产，核对 `.sha256` 与 `--version`。
8. 清理临时构建目录（保留需要的数据目录/用户设置）。

## 4. 仓库设置建议

- Issues 开启；Discussions 用于安装/使用/参数交流；私密漏洞报告开启。
- 合并策略：squash-only，合并后删除分支。
- `main` 保护：要求 CI 通过、禁止 force push/删除；发布 tag 不受影响。
- Dependabot：Cargo 每周、GitHub Actions 每月，见 `.github/dependabot.yml`。
- 公开前检查：公开树中无内部开发文档（AGENTS/宪法、内部报告/规格、检查点/进度记录）、无内部路径、
  无个人路径（README/截图/日志同样检查）；公开文档相对链接有效。

## 5. 安全响应

按 [SECURITY.md](../SECURITY.md) 处理私密报告；修复版本发布前不要公开细节。
