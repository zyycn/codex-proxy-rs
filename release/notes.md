# v3.61.1-rc.1

Codex OAuth 的 SSE 请求复用同一条上游 WebSocket 时，若本轮配置与历史前缀匹配，网关只发送新增输入，无需跨轮缓存对话正文
