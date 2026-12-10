## 变更说明

<!-- 说明为什么需要这个改动、做了什么；大改动请先关联 Issue。 -->

## 关联 Issue

<!-- 例如 Closes #123；无则写“无”。 -->

## 变更类型

- [ ] Bug 修复
- [ ] 新功能
- [ ] 界面 / 交互调整
- [ ] 重构 / 性能优化
- [ ] 文档 / 构建 / 发布
- [ ] 其他

## 影响平台

- [ ] Linux
- [ ] Windows
- [ ] macOS
- [ ] 与平台无关 / 仅文档

## 验证

- [ ] `scripts/test.sh`（fmt + clippy + workspace 测试）
- [ ] `scripts/e2e.sh`（真实 ffmpeg 端到端自检）
- [ ] UI 变化已重拍 `docs/screenshots/`（如适用）
- [ ] 手动验证步骤见下方

<!-- 贴关键命令、输出或截图；涉及 ffmpeg 行为时请注明 ffmpeg 版本与硬件。 -->

## 检查清单

- [ ] 未复制 FFmpegFreeUI / LakeUI 的代码或资源
- [ ] 用户可见文案为简体中文，且没有暴露本机路径/账号等隐私
- [ ] 新增/修改行为有对应测试；无法测试的原因已说明
- [ ] 文档（README / TESTING / FEATURE-MATRIX / 变更日志）已同步（如适用）
- [ ] 没有提交密钥、token 或大体积构建产物
