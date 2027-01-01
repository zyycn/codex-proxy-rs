---
name: cpr-dev-guide
description: Codex Proxy RS 技术分析、排障、开发、修复、优化、重构、审查与验收。含只读 Issue 排查、PR 审查、上游协议对齐及文档或技能维护
---

# 开发指南

1. 核对工作区、目标版本与已有改动。按 [CodeGraph 约定](../../../AGENTS.md#codegraph)追溯调用链，核实[问题与方案依据](../../../CONTRIBUTING.md#问题与方案依据)
2. 按[架构](../../../docs/architecture.md)与[项目约定](../../../CONTRIBUTING.md#项目约定)明确验收条件，确保职责清晰、边界清晰。先验证现有能力能否满足诉求，确认缺口再扩展。新增状态、校验或恢复逻辑须有风险依据

## 核对兼容范围

合同变更同步仓内调用方、SDK 与测试。按实际调用方和支持承诺验证版本组合，不为假设场景增设分支

区分参数透传与语义实现。新增或扩大兼容范围（含模拟上游行为）须说明调用方、影响、备选方案并获明确同意。普通修复、提交或推送授权不涵盖此项

## 按影响读取

跨领域合并查阅。纯文档只核实相关事实

| 范围 | 必读与检查 |
| --- | --- |
| 界面、文案、样式、交互、`frontend/`、`.vue`、插件前端 | [前端流程](references/frontend.md) |
| `modules/ui/` 组件、入口、共享实现、API、文档或示例 | [前端流程](references/frontend.md)与[组件库流程](references/ui-library.md) |
| 插件、SDK、Runtime、宿主扩展 | [职责边界](references/plugin-boundaries.md)与所用 [SDK 合同](../../../backend/crates/gateway-plugin/sdk/README.md)。独立插件加读 [cpr-plugin-dev](../cpr-plugin-dev/SKILL.md) |
| 后端行为、目录、配置、迁移、Rust | [后端流程](references/backend.md)，独立插件 Rust 仅读 [Rust 节](references/backend.md#rust) |
| 官方接口、客户端、SDK、协议 | [对照官方实现](references/upstream.md#对照官方实现)。升级、对齐或传输排查加读[传输排查](references/upstream.md#上游版本对齐与传输排查) |
| 上游接入、转发、协议转换、报文改写 | [透明转发](references/upstream.md#透明转发) |
| 页面请求、管理端或模型客户端 HTTP／WS 接口 | 查 [API](../../../docs/api.md) 对应章节，沿调用链核实执行路径，优先复用现有接口 |
| 客户端错误、失败提示、后台任务状态 | [错误文案](references/error-messages.md) |
| 内置 Provider、客户端协议、平台设置、后台任务 | [Provider 与协议边界](../../../docs/architecture.md#5-provider-与协议边界)。固定上游须有端点依据，按能力选路须核实协议与账号范围。选号变更验证满载与取消 |
| 跨层状态、测试增删改及审查 | [测试维护](references/testing.md) |
| 部署、`deploy/`、数据库迁移 | [部署](../../../deploy/README.md)相关章节，按需保留旧配置。迁移加读[迁移规范](../../../backend/migrations/README.md)与[冻结规则](../../../backend/migrations/README.md#冻结规则) |
| 编修文档或技能，变更用法、合同、职责、约束或运维操作 | [文档检查](references/documentation.md) |

## 复核与交付

- 依[审查标准](../../../CONTRIBUTING.md#审查标准)复核完整差异与共享调用方。审查按[输出规范](../../../AGENTS.md#code-review-rules)交付
- **开发与审查**　最终回复须说明职责是否清晰、边界是否清晰
- **文档与技能**　先查已有约定，同一规则只在[归属处](../../../CONTRIBUTING.md#内容归属)补缺。删去不影响判断或操作的文字，个案不立通则
- 文案直述事实或动作，保留条件、权限、后果与恢复办法。用户内容及诊断事实保持原样
- 按[验证](../../../CONTRIBUTING.md#验证)与本轮分工复验原场景，补测夹具绕过的路径。记录依据、命令、结果及偏差，区分通过、失败、跳过与未执行
- 获准提交时，功能与回归测试一并提交，独立修复分开
