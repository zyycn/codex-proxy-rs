# v3.66.0-rc.2

## 优化改进

- 账号列表默认按创建时间从早到晚排列，按套餐排序时将展示名相同的账号排在一起
- 插件管理页可读取任意内容类型的模型响应，包括错误响应

## 问题修复

- 修复 OpenAI Responses 转为 Chat Completions 流时，仅发送 `assistant` 角色帧就无法重试的问题，重试时保留响应 ID 且不重复发送角色帧
- 仅启用请求阶段中间件且原样透传未读取的响应正文时，收到无输出的 `response.created` 或 `response.in_progress` 后仍可按规则重试或换号
- 修复单个模型目录插件恢复失败导致其他模型目录无法更新的问题
- 修复插件子字段的默认值意外启用可选配置组的问题

## 升级须知

- 移除 OpenAI SIWC 支持。升级前请备份数据库，升级后原 SIWC 账号、分组关系和排班将归档到 `retired_openai_siwc_accounts`。归档和备份均含凭据，请按生产库权限保护
- 原分组及 Key 绑定保留。如需继续使用原 SIWC 账号，请通过 Codex OAuth 重新授权并加入对应分组，按需重新设置排班
- 调用 `/api/admin/accounts/oauth/start` 时请移除 `authenticationKind` 和 `agentName`
- 读取账号模型限流信息时，请勿依赖已移除的 `quota.modelRateLimits[].recoveryProbeRequired` 字段
