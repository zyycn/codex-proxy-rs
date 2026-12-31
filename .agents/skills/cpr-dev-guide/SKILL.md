---
name: cpr-dev-guide
description: Codex Proxy RS 开发、排障、优化、重构、审查、文档及验收，含 Issue 与 PR 技术判断、上游协议接入和客户端或 SDK 对齐
---

# 开发指南

1. **定位**　核对工作区、目标版本与已有改动。按 [CodeGraph 约定](../../../AGENTS.md#codegraph)追溯调用链，定位首次偏差
2. **求证**　据源码、诊断或对照复现核实[问题与方案依据](../../../CONTRIBUTING.md#问题与方案依据)
3. **设计**　按[架构](../../../docs/architecture.md)与[项目约定](../../../CONTRIBUTING.md#项目约定)明确职责和验收条件。复用现有判断，新增状态、校验或恢复逻辑须有风险依据和能力缺口

## 核对兼容范围

合同变更同步仓内调用方、SDK 与测试。按实际调用方和支持承诺验证版本组合，不为假设场景增设分支

区分参数透传与语义实现。新增或扩大兼容范围（含模拟上游行为）须说明调用方、影响、备选方案并获明确同意。普通修复、提交或推送授权不涵盖此项

## 按影响读取

跨领域合并查阅，纯文档限事实核验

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
| 文档、用法、公开合同、职责、约束、运维操作 | [文档检查](references/documentation.md) |

## 复核与交付

- 按[审查标准](../../../CONTRIBUTING.md#审查标准)复核完整差异。查成功与失败路径、共享调用方、重复逻辑、冗余状态、失效引用及无依据的行为变化。审查遵循[输出规范](../../../AGENTS.md#code-review-rules)
- 文案直述事实或动作，保留条件、权限、后果和恢复办法。用户内容、诊断事实保持原样
- 按[验证](../../../CONTRIBUTING.md#验证)与本轮分工复验原场景，补测夹具绕过的路径。记录依据、命令、结果及规范偏差。区分通过、失败、跳过、未执行，列明范围与缺口
- 获准提交时，功能与回归测试一并提交，独立修复分开。核对提交信息和共同作者
