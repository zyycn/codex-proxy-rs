---
name: cpr-release
description: Codex Proxy RS 的版本规划、发布说明、Telegram 版本公告的频道推送与群内发布、正式或预发行发布、失败恢复与产物验收；部署重启和普通 Git tag 清理不属于发版
---

# 发版

## 范围与授权

沿用用户确定的版本、范围与授权，准备版本或询问能否发布不执行远程写入；明确发布时完成已授权步骤，无需重复确认

仅打 tag 不自动扩展为完整发版，发布也不包含运行实例升级或合并实验功能

稳定版与 alpha、beta、rc 从 `main` 发布，exp 从对应 `experimental/<用途>` 分支发布

其他仓库使用其发布入口与规则，不套用本仓库路径

## 必须保持的边界

- Codex 兼容性变化按[问题与方案依据](../../../CONTRIBUTING.md#问题与方案依据)核对已有依据与验证范围，缺少依据列为发行风险，不以 CI 通过代替
- `release/publish --check <version>` 只读检查发行准备条件；不带 `--check` 会提交、打 tag、推送并触发工作流，实际发布仍需相应授权
- 同版本失败先区分[续跑原任务与修复源码后重发](references/operations.md#恢复与验收)：前者沿用原提交；后者仅在版本尚未公开时清理失败的版本提交，再生成唯一的版本提交。已发布的 tag 和产物保持不变
- 准备说明时不改版本。发行提交更新构建版本，不改通道表，提交范围见[发布说明](references/preparation.md#发布说明)。发布后回读 `main:release/version.yaml` 的 `published`，核对公开通道
- 预发行不得覆盖 GitHub Latest 或镜像 `latest`，完成后回读核对
- 编写发布说明时按[发布说明](references/preparation.md#发布说明)从完整差异中选出重点，单独核对升级风险，再通读整篇检查取舍和排版
- GitHub Release 公开后由 AstrBot 自动推送到 Telegram 官方频道。常规发版不另发频道帖或群公告
- 实际发版交付版本、提交、Release／工作流链接与结果，未完成构建或缺失产物时不称发布成功

## 按任务读取

只读当前阶段指定章节。准备文案不加载执行流程，实际发布前核对入口的完整副作用

| 任务 | 读取范围 |
| --- | --- |
| 推荐版本号 | [基线与版本](references/preparation.md#基线与版本) |
| 为待发版本编写发布说明 | [基线与版本](references/preparation.md#基线与版本)、[发布说明](references/preparation.md#发布说明) |
| 审阅、精简或翻译已有发布说明 | [发布说明](references/preparation.md#发布说明)，核对对应版本的事实，保留原有范围。单纯审阅不改文件，明确要求更新已发布页面时才按[页面更新](references/operations.md#更新已发布页面)执行 |
| 预览、核对、编辑或补发 Telegram 频道公告，或单独发群公告 | [Telegram 版本公告](references/telegram.md)，先区分官方频道和目标群 |
| 检查发行条件 | [发行准备检查](references/preparation.md#发行准备检查) |
| 实际发布 | 完成[版本与说明准备](references/preparation.md)，依次执行[通道核对](references/operations.md#发行通道核对)、[执行发版](references/operations.md#执行发版)和[恢复与验收](references/operations.md#恢复与验收) |
| 失败恢复或验收 | [恢复与验收](references/operations.md#恢复与验收)，先确定已完成步骤，不直接重跑入口 |
| 实验版 | 在对应阶段补读[实验流程](references/experimental.md)；实际发布必须覆盖分支与版本、发布能力、文案和执行与验收 |
| 修复代码、工作流或常规文档 | 使用 [cpr-dev-guide](../cpr-dev-guide/SKILL.md)，有 PR 任务再使用 [cpr-github-pr](../cpr-github-pr/SKILL.md) |
