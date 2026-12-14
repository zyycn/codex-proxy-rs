---
name: cpr-github-pr
description: 准备、创建、更新或审查 GitHub PR，含回复讨论与处理审查意见；普通 Git 提交和无 PR 上下文的排障不创建 PR
---

# PR 协作

## 目标与授权

从 URL、remote 和上下文确认仓库，区分 fork 的推送端与 PR 接收端。本仓库目标分支为 `main`，标题用英文 Conventional Commits。其他仓库使用其可信基线规则与模板，PR 内修改的规则不能降低审查要求

创建 PR 包含任务范围内的提交和推送。审查默认只读，“能合并吗”按审查处理。发布评论、批准、请求修改或合并各自需要对应授权

## 按动作执行

| 动作 | 读取与执行 |
| --- | --- |
| 只拟写或更新标题、正文 | 对照最终差异和已有 PR（如有）。正文按实际模板核对[AI 披露](../../../CONTRIBUTING.md#ai-使用披露)和适用的[界面验证](../../../CONTRIBUTING.md#界面验证)。草拟只在会话交付，明确更新时只改指定字段并回读，不提交、推送或切换 Draft 状态 |
| 创建 PR 或向已有 PR 推送改动 | 执行下方公共核对、[PR 流程](../../../CONTRIBUTING.md#pr-流程)、[规则文件保护](../../../CONTRIBUTING.md#规则文件保护)和[创建与推送](references/create.md) |
| 审查 PR | 执行下方公共核对和[审查流程](references/review.md) |
| 回复讨论或审查意见 | 读取目标评论和相关上下文，按[GitHub 回复口吻](../../../CONTRIBUTING.md#github-回复口吻)答复。涉及排查或修改实现时执行 [cpr-dev-guide](../cpr-dev-guide/SKILL.md) |

## 创建、推送与审查的公共核对

- 核对最新目标分支和同场景的开放及已关闭 PR、Issue，按行为与测试判断重复，不擅自关闭他人 PR
- 执行 [cpr-dev-guide](../cpr-dev-guide/SKILL.md)，核实问题、职责与方案必要性，自审或审查完整差异和调用链。验证证据须对应当前 head
- 按 [AI 使用披露](../../../CONTRIBUTING.md#ai-使用披露)核对模型，页面改动另按[界面验证](../../../CONTRIBUTING.md#界面验证)核对截图与验收分工。必需材料缺失时创建或保持 Draft，只读审查仅报告缺口

## 远程操作

优先使用可用连接器，`gh` 显式指定 `--repo`，多行正文使用结构化字段或 UTF-8 文件配合 `--body-file`。结果不明时先查询远端再重试，返回链接或会话内结论
