# v3.60.3

## 优化改进

- Codex 出站 HTTP/2 使用与官方客户端一致的 h2 0.4.19

## 问题修复

- 修复 Antigravity 原生调用 Claude 时因历史缺少工具 ID 导致的请求失败，自动补齐可唯一配对的工具调用和结果 ID
- 修复插件取消请求排队时过早触发确认超时导致会话被关闭的问题
- 对齐 xAI 与 Grok CLI 的连接行为，原生 Responses 保留上游 SSE 帧，并过滤来自下游的代理和客户端环境头

## 升级须知

- xAI 原生续接失效时返回 `previous_response_not_found`，由客户端携带完整历史重发
