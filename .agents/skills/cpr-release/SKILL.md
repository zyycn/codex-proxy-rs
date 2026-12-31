---
name: cpr-release
description: Codex Proxy RS 版本规划、发布说明、Telegram 公告、正式及预发行发布、失败恢复与产物验收。排除部署重启与普通 tag 清理
---

# 发版

## 范围与授权

- 沿用已定版本、范围及授权。文案、预检、发布咨询均只读远端。获准发布后执行，无需重复确认
- 打 tag、发布、升级实例、合并实验功能各按授权办理。其他仓库遵循各自发行流程
- 正式版及 alpha、beta、rc 从 `main` 发布，exp 从 `experimental/<用途>` 发布

## 发行约束

- **依据**　Codex 兼容变更按[问题与方案依据](../../../CONTRIBUTING.md#问题与方案依据)核实。证据不足列为风险，CI 通过不能替代
- **说明**　按[发布说明](references/preparation.md#发布说明)覆盖用户可感知的变化，另核升级风险。准备阶段只改说明
- **入口**　`release/publish --check <version>` 只读。不带 `--check` 将提交、打 tag、推送并触发工作流。发行提交只更新构建版本、说明及必要的接口弃用清单
- **恢复**　先判定[续跑或重发](references/operations.md#恢复与验收)。续跑沿用原提交。仅未公开版本允许修复后重发，且只保留一个版本提交。已发布 tag 与产物不可改
- **验收**　回读 `main:release/version.yaml` 的 `published`。预发行不得覆盖 GitHub Latest 或镜像 `latest`。频道自动推送，勿重复发帖或另发群公告
- **交付**　版本、提交、Release 与工作流链接、实际结果。构建未完或产物缺失不得报成功

## 按任务读取

| 任务 | 必读 |
| --- | --- |
| 推荐版本 | [基线与版本](references/preparation.md#基线与版本) |
| 编写或补全说明 | [基线与版本](references/preparation.md#基线与版本)、[发布说明](references/preparation.md#发布说明) |
| 审阅、精简、翻译 | [发布说明](references/preparation.md#发布说明)。核实版本事实，保留原有范围。仅审阅不改文件 |
| 修改已发布页面 | 明确获准后按[页面更新](references/operations.md#更新已发布页面)执行 |
| Telegram 公告 | [频道与群](references/telegram.md)，区分预览、核验、编辑、补发及发群 |
| 预检 | [发行准备检查](references/preparation.md#发行准备检查) |
| 实际发布 | [版本与说明准备](references/preparation.md) → [通道核对](references/operations.md#发行通道核对) → [执行发版](references/operations.md#执行发版) → [恢复与验收](references/operations.md#恢复与验收) |
| 恢复、验收 | [恢复与验收](references/operations.md#恢复与验收)，先查进度 |
| 实验版 | 加读[实验流程](references/experimental.md)对应章节，实际发布读全文 |
| 修复代码、工作流或常规文档 | [cpr-dev-guide](../cpr-dev-guide/SKILL.md)，涉及 PR 加用 [cpr-github-pr](../cpr-github-pr/SKILL.md) |
