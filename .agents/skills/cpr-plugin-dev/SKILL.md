---
name: cpr-plugin-dev
description: Codex Proxy RS 独立网关插件的开发、排障、审查、验收、构建、打包与分发
---

# 网关插件开发

## 先读职责边界

确认用途、工程位置、目标宿主版本与平台，沿用已有工程，不把插件源码放进宿主 workspace

- 仅构建、打包或分发已有插件时，直接按下表读取对应步骤。若需排查或改动实现，再进入开发流程
- 开发、排查、审查或验收实现时，执行 [cpr-dev-guide](../cpr-dev-guide/SKILL.md)，先读[插件职责边界](../cpr-dev-guide/references/plugin-boundaries.md)。仅修改宿主能力时由开发指南处理
- 核对运行宿主、[SDK 版本](../../../backend/crates/gateway-plugin/sdk/Cargo.toml)、[宿主支持清单](../../../backend/crates/gateway-plugin/runtime/plugin-host-compatibility.json)与 CLI。清单、进程与能力版本分别判断，按[完整信任](../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#完整信任)评估进程边界
- 核对 `contributes` 声明的处理器和 `bindings` 的实际挂载范围，业务改写限于用户授权

## 按当前步骤读取

| 当前工作 | 入口 |
| --- | --- |
| 选择、使用或审查能力 | [能力与方法](../../../backend/crates/gateway-plugin/sdk/docs/capabilities.md#能力与方法)及所用能力章节，不以已有调用能编译代替合同核对 |
| 开发、排查或审查清单与 Rust 处理器 | [实现参考](references/implementation.md)、所用 SDK 类型；涉及清单字段时读[清单](../../../backend/crates/gateway-plugin/sdk/docs/manifest.md)对应章节 |
| 创建、修改或审查页面 | [页面参考](references/frontend.md)，不需要页面的插件不创建前端 |
| 准备工程或联调依赖 | [工程与依赖](references/development.md#工程与依赖)，需要示例时再读[复用示例](references/development.md#复用示例) |
| 构建或打包 | [构建与打包](references/development.md#构建与打包) |
| 实际验收 | [验证与交付](references/development.md#验证与交付)，按实现范围验证 |
| 分发插件 | [发布与安装来源](references/development.md#发布与安装来源)，不自动进入宿主发版流程 |
| 修改插件文档 | [文档检查](../cpr-dev-guide/references/documentation.md) |

## 交付

按任务说明源码与产物位置、兼容范围、能力与绑定、实际验证及缺口。只报告本次生成的安装包，目标环境业务验证成功后才能称为已生效

修改源码不默认授权在目标实例安装启用、调用真实上游或发布，沿用用户当前授权判断后续动作
