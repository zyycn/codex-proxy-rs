# v3.69.0-rc.4

## 新增功能

- 主动重置卡新增「混合触发」，剩余周额度降至设定值或卡片临期时均可自动用卡
- OpenAI OAuth 账号可查看登录设备，支持单独登出其他设备或登出全部设备
- 有 Sound 权限的 OpenAI 付费 OAuth 账号可生成和续写音频、查询公共音色，Codex CLI 需单独[配置 MCP 服务](https://github.com/zyycn/codex-proxy-rs/blob/v3.69.0-rc.4/deploy/README.md#sound-和视频工具)

## 问题修复

- 修复表格刷新后「最后使用」一栏显示的时间不准确的问题

## 升级须知

- 通过管理 API 更新运行设置时，须同时提交 `resetCreditOnLowWeeklyQuota` 和 `resetCreditAlsoOnExpiry`，沿用原用卡策略时将后者设为 `false`
- 通过插件 SDK 写入运行设置时，需保留新增的 `reset_credit_also_on_expiry` 字段
