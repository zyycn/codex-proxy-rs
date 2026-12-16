# v3.66.0-rc.4

## 新增功能

- OpenAI 图像生成接口支持 SSE 流式返回预览图和最终图片
- OpenAI、xAI 和 Antigravity 支持透传客户端标识与版本，可按平台或单个 API Key 设置
- 账号列表支持按分组名称排序，可在列设置中显示出站代理
- 请求耗时详情可查看上游返回的模型首字、生成和首次可见输出前的推理耗时
- 管理员可通过 `GET /api/admin/system/logging` 查看日志队列占用、拒收数量和写盘耗时

## 优化改进

- 减少 WebSocket 发送长对话时的内存占用
- 文件日志可选异步轮转，默认关闭，开启后断电时可能丢失更多未写盘的日志
- 可单独关闭 HTTP 入口报文转储，保留模型请求和上游报文
- 更新 OpenAI 账号的图像模型白名单预设
- Codex 密钥配置模板不再默认声明支持 Daybreak

## 问题修复

- 修复 GitHub Copilot 等客户端携带 `prompt_cache_breakpoint` 时，Codex OAuth 上游返回 400 或流内报错的问题
- 使用官方 OpenAI API Key 时，网关会拒绝上游不支持的 WebSocket 中断请求，当前回复可继续接收
- 修复 WebSocket 临时降级后，同一会话持续使用 HTTP 的问题，冷却结束后新请求可重新尝试 WebSocket
- 修复部分 Codex 账号重复显示每周额度的问题
- 修复仪表盘加载时卡片高度跳动和插件状态标签换行的问题
