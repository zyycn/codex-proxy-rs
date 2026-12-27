# v3.70.0-rc.4

## 优化改进

- 大账号池下缩短选号等待时间，账号释放并发名额后更快唤醒排队请求
- 减少 OpenAI Responses 处理长对话历史和转发流式响应时的重复解析
- 语音听写支持边接收边转发音频，未命中需要完整正文的中间件时可减少内存占用
- 加快用量记录深度翻页和并发曲线查询
- 减少插件传输大请求和流式响应时的内存拷贝

## 问题修复

- 修复同一会话并发提交完整历史时，OpenAI 请求因原连接忙碌而过早回退到 HTTP 的问题
- 修复管理端刷新请求记录时列表短暂清空的问题
- 账号额度刷新后立即显示新数据，无需等刷新动画结束

## 升级须知

- **宿主仅支持 RPC v9，旧版插件无法加载**。升级前请让插件作者用[新版 SDK](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0-rc.4/backend/crates/gateway-plugin/sdk/README.md#帧与会话)重新构建，再用同版 CLI 打包
- 语音听写的完整表单受 `responsesMaxDecompressedBodyBytes` 限制，默认 64 MiB，超限返回 413
- 从 RC.2 或更早版本升级前，请先备份数据库、停止流量并关闭旧实例，详见 [RC.3 升级须知](https://github.com/zyycn/codex-proxy-rs/releases/tag/v3.70.0-rc.3#升级须知)
