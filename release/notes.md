# v3.66.0

## 新增功能

- 使用 Codex OAuth 账号时，客户端可将完整视频直传上游，再通过 MCP 读取元数据、画面和音频，详见[视频直传与读取](https://github.com/zyycn/codex-proxy-rs/blob/v3.66.0/docs/api.md#视频直传与读取)
- OpenAI 图像生成接口支持通过 SSE 流式返回预览图和最终图片
- OpenAI、xAI 和 Antigravity 支持按平台或单个 API Key 透传客户端标识和版本
- 「重试与换号」支持设置同账号重试次数，设为 0 可关闭
- 「分析统计」的请求详情可查看 WebSocket 续写失败原因，对比历史重放前后的缓存用量
- 请求耗时详情可查看上游返回的模型首字、生成和首次可见输出前的推理耗时

## 优化改进

- Chat Completions 复用同一条 Codex OAuth WebSocket 连接时，符合续写条件的请求只向上游发送新增输入，客户端仍需提交完整历史
- 账号、模型或模型组额度耗尽，或上游明确指出当前账号不支持目标模型时，网关可在安全重放的前提下重选账号，即使换号次数设为 0
- 账号列表默认按创建时间从早到晚排列，支持按分组名称排序和显示出站代理
- Codex 密钥配置模板不再默认声明支持 Daybreak
- 管理员可查看文件日志队列与写盘指标，也可单独关闭 HTTP 入口报文转储
- 文件日志支持异步轮转，默认关闭，开启后断电时可能丢失更多未写盘的日志

## 问题修复

- 修复 Codex Live 通话切换网关实例后无法重连或挂断的问题
- 修复 WebSocket 临时降级后，同一会话在冷却结束后仍持续使用 HTTP 的问题
- 使用官方 OpenAI API Key 时，网关会拒绝上游不支持的 WebSocket 中断请求，当前回复可继续接收
- 修复 GitHub Copilot 等客户端携带 `prompt_cache_breakpoint` 时 Codex OAuth 请求报错的问题
- 修复流式请求仅返回助手角色或无内容的前导事件后无法安全重试的问题
- 修复部分 Codex 账号重复显示每周额度的问题
- 修复「分析统计」无法查询 30 天前已保留记录的问题，单次最多查询 366 天
- 修复单个模型目录插件恢复失败导致其他模型目录无法更新的问题
- 修复插件子字段的默认值意外启用可选配置组的问题
- 修复窄屏布局错位和 PWA 标题栏遮挡弹窗的问题

## 升级须知

- **移除 OpenAI SIWC 支持。** 升级前请备份数据库。原 SIWC 账号、分组关系和排班将归档至 `retired_openai_siwc_accounts`，归档和备份均含凭据，请按生产库权限保护
- 原分组和密钥绑定保留。要继续使用原 SIWC 账号，请通过 Codex OAuth 重新授权，加入对应分组并按需重设排班
- 调用 `/api/admin/accounts/oauth/start` 时请移除 `authenticationKind` 和 `agentName`
- 读取账号限流信息时，请移除对 `quota.modelRateLimits[].recoveryProbeRequired` 的依赖
- OpenAI 过载、模型容量不足和普通 `503 server_error` 共用同账号重试上限，普通 `503 server_error` 默认重试次数从 5 次降至 3 次
- 更新运行设置时，管理 API 须传入 `maxSameAccountRetries`，插件 SDK 须提供 `max_same_account_retries`
- 插件错误详情中的 `same_account_transient_retry` 不再返回 `max_retries`，请从运行设置读取重试上限
