# v3.62.1-rc.4

## 问题修复

- 通过 Antigravity OAuth 使用 Gemini Chat 时，沿用同一会话 ID 并回传完整历史，网关可在同一进程内为匹配的助手回复和工具调用补回原始思考签名
- 修复 Antigravity 桌面版更新检查因官方下载页重定向而失败的问题
- 使用 Codex Core `0.175.0-alpha.3` 及以上画像时，发往受信任官方端点的已认证 Responses 请求按 Core 规则携带安装 ID；Images、Search 和 Live 请求不再附加该请求头
