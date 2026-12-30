---
name: cpr-dev-guide
description: Codex Proxy RS 的评估、排障、开发、优化、修复、重构、自审、审查、文档与验收。适用于简短追问、Issue 和 PR 中的技术处理、上游协议接入与客户端或 SDK 对齐
---

# 开发指南

开发、自审和审查遵守同一套规范，解决根因，明确职责，场景特有的规则留在对应模块

- 确认工作区、目标版本和已有改动，按 [CodeGraph 约定](../../../AGENTS.md#codegraph)定位实现。按[问题与方案依据](../../../CONTRIBUTING.md#问题与方案依据)从触发场景追到最早偏离预期处，用源码、诊断或对照复现核实原因，再评估建议的改法
- 按[架构](../../../docs/architecture.md)和[项目约定](../../../CONTRIBUTING.md#项目约定)确定验收条件。复用职责方的判断，新增状态、校验或恢复逻辑须有实际风险和现有能力缺口

## 核对兼容范围

合同变化时同步仓内调用方、SDK 和测试。按真实调用方和支持承诺验证版本组合，不为假设的旧版、插件或降级场景加分支

透传参数不代表网关实现其语义。新增或扩大兼容（含模拟上游行为）须说明调用方、影响和备选方案，取得用户明确同意。一般修复、提交或推送授权不含扩展兼容

## 按影响读取

按行为和文件叠加。纯文档任务只补核实事实所需的领域条款

| 涉及范围 | 必读与检查 |
| --- | --- |
| 界面、文案、样式、交互、`frontend/`、`modules/ui/`、插件前端或 `.vue` | [前端流程](references/frontend.md) |
| `modules/ui/` 的组件、入口、共享实现、公开 API、组件页或示例 | [组件库流程](references/ui-library.md) |
| 插件、SDK、Runtime 或宿主扩展 | [插件职责边界](references/plugin-boundaries.md)与所用 [SDK](../../../backend/crates/gateway-plugin/sdk/README.md) 合同。独立插件叠加 [cpr-plugin-dev](../cpr-plugin-dev/SKILL.md) |
| 后端行为、目录、配置、迁移或 Rust | [后端流程](references/backend.md)，独立插件 Rust 只读 [Rust 节](references/backend.md#rust) |
| 官方接口、客户端、SDK 或协议 | [对照官方实现](references/upstream.md#对照官方实现)，升级、对齐或传输排查另读[传输排查](references/upstream.md#上游版本对齐与传输排查) |
| 上游接口接入、转发、协议转换或报文改写 | [透明转发](references/upstream.md#透明转发) |
| 页面请求、管理端或模型客户端 HTTP／WS 接口 | 查 [API](../../../docs/api.md) 对应章节，从调用方追到实际执行，优先复用已有接口 |
| 客户端错误、失败提示或后台任务状态文案 | [错误文案](references/error-messages.md) |
| 内置 Provider、客户端协议、平台设置或后台任务 | [Provider 与协议边界](../../../docs/architecture.md#5-provider-与协议边界)。固定上游须有端点依据，按能力选路核实协议与账号范围，选号变更验证满载和取消 |
| 跨层状态或测试的增删、修改与审查 | [测试维护](references/testing.md) |
| 部署、`deploy/` 或数据库迁移 | [部署](../../../deploy/README.md)相关章节，旧配置按需保留。迁移另读[迁移规范](../../../backend/migrations/README.md)和[冻结规则](../../../backend/migrations/README.md#冻结规则) |
| 文档、用法、公开合同、职责、约束或运维操作变化 | [文档检查](references/documentation.md) |

## 复核与交付

- 按[审查标准](../../../CONTRIBUTING.md#审查标准)复核完整差异。从合同追到成功和失败的最终出口，从共享改动反查所有调用方。检查重复逻辑、冗余状态、失效引用及无依据的行为变化。审查按[审查输出](../../../AGENTS.md#code-review-rules)报告
- 文案先说事实或动作，保留条件、权限、后果和恢复方法。用户内容与诊断事实保持原样
- 按[验证](../../../CONTRIBUTING.md#验证)和本轮分工复验原场景，补验夹具绕过的路径。记录依据、命令、结果和规范偏差，交付说明范围与缺口，区分通过、失败、跳过和未执行
- 获准提交时，功能与回归测试一起提交，独立修复分开提交。核对提交消息和共同作者
