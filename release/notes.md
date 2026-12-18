# v3.67.0

## 新增功能

- OpenAI 上游过载且建议等待时间超过上限时，可选择尝试换号（默认）、直接返回错误或按自定义间隔重试同一账号
- OpenAI 请求诊断新增各阶段的推理项数量、首个推理项位置，以及上游报告的推理项移除数量和原因

## 优化改进

- OpenAI Responses 的 HTTP 流支持边接收边解压 gzip 和 zstd，分块传输结束后可复用连接
- 减少通过 HTTP 和 WebSocket 发送大型 Responses 请求时的内存复制
- 将 Chat Completions 转为 Responses 或预热额度时，默认请求上游省略不需要的响应字段
- 账号亲和设为「优先」或「严格」时，缺少 Codex 会话标识的 OpenAI Responses 和 Chat Completions 请求会依次参考 `X-Session-ID` 和 `X-Conversation-ID` 选择账号

## 问题修复

- 修复 OpenAI Responses 换号时仍向新账号发送原会话、线程和窗口标识的问题
- 修复指定客户端身份后，Responses 请求中的 `client_metadata.originator` 仍沿用原值的问题
- 修复 OpenAI 明确告知刷新令牌失效后，后台仍反复尝试续期的问题
- 修复 OpenAI 工具限流被误判为账号限流的问题，收到 `tool_rate_limit_exceeded` 时直接返回上游错误
- 修复跨平台转发时可能将客户端的 Google API Key 带入 OpenAI 请求的问题
- 修复部分窗口下账号列表高度固定、分页下方留白过大的问题

## 升级须知

- 调用 `POST /api/admin/settings/update` 保存设置时，须一并提交 `overloadWaitAction` 和 `overloadRetryDelaysSeconds`，可沿用读取设置时返回的值
- 通过管理 API 手动刷新或仅用刷新令牌导入 OpenAI 账号时，若上游以 `401` 明确告知刷新令牌失效，错误码从 `50201` 改为 `40001`，请重新授权该账号
- 视频 MCP 握手和工具发现改为从上游读取协议版本和工具定义，当前 Client Key 需能使用至少一个 OpenAI OAuth 账号
