---
name: cpr-plugin-dev
description: Codex Proxy RS 独立网关插件的开发、排障、审查、验收、构建、打包与分发
---

# 网关插件

## 先读职责边界

核准用途、工程、宿主版本与平台。沿用独立工程，源码置于宿主 workspace 外

- 仅构建、打包、分发已有插件，直查下表。涉及实现、排障、审查或验收，先按[开发指南](../cpr-dev-guide/SKILL.md)划定[插件职责](../cpr-dev-guide/references/plugin-boundaries.md)。仅改宿主走开发指南
- 比对运行宿主、[SDK 版本](../../../backend/crates/gateway-plugin/sdk/Cargo.toml)、[宿主支持清单](../../../backend/crates/gateway-plugin/runtime/plugin-host-compatibility.json)与 CLI。分别核对清单、进程协议、能力版本，按[完整信任](../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#完整信任)评估进程边界
- 核对 `contributes` 处理器及 `bindings` 挂载范围。业务改写限于用户授权

## 按需查阅

| 任务 | 依据 |
| --- | --- |
| 能力选用与审查 | [能力与方法](../../../backend/crates/gateway-plugin/sdk/docs/capabilities.md#能力与方法)及对应能力合同 |
| 清单、Rust 处理器 | [实现参考](references/implementation.md)、相关 SDK 类型与[清单字段](../../../backend/crates/gateway-plugin/sdk/docs/manifest.md) |
| 页面 | [页面参考](references/frontend.md)，无页面需求不建前端 |
| 工程与联调 | [工程与依赖](references/development.md#工程与依赖)，按需[复用示例](references/development.md#复用示例) |
| 构建、打包 | [构建与打包](references/development.md#构建与打包) |
| 验收 | [验证与交付](references/development.md#验证与交付) |
| 分发 | [发布与安装来源](references/development.md#发布与安装来源)，不触发宿主发版 |
| 文档 | [文档检查](../cpr-dev-guide/references/documentation.md) |

## 交付

列明源码位置、本次产物、兼容范围、能力与绑定、验证结果及缺口。目标环境业务验证通过方可判定生效

源码修改授权不含目标实例安装启用、真实上游调用或发布
