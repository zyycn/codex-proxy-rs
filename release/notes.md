# v3.70.0-rc.3

## 新增功能

- 支持[多节点部署](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0-rc.3/deploy/cluster.md)，可分别扩容 Gateway 和 Worker
- 支持通过 ChatGPT OAuth 账号调用 `/v1/audio/transcriptions` 将录音转为文字，分组可单独关闭默认开启的语音听写
- 支持按最近 60 秒限制每个账号的请求次数，可设置全局默认值或单独调整账号，默认不限
- OpenAI 可在同一 Client Key 换号后沿用会话标识和缓存键，默认仍按账号隔离
- 插件可读取业务备份归档并上传到自定义存储

## 优化改进

- 减少请求排队、账号调度和用量统计对 PostgreSQL 与 Redis 的访问
- macOS、Windows 和 Linux 的 Desktop 自动预设随官方版本更新听写和账号请求的浏览器标识
- 更新三套 CLI 预设的内置版本，听写和账号请求沿用 CLI 的 User-Agent

## 问题修复

- 修复部分 OpenAI 账号缺少工作区 ID 时无法管理登录设备的问题
- 修复导入用量记录后部分时段重复统计或遗漏 Token 的问题
- 修复请求取消后排队名额未及时释放，以及单个 Key 结算失败阻塞其他 Key 的问题
- 修复删除已不存在的 S3 备份时仍提示失败的问题

## 升级须知

- 升级前请备份数据库、停止流量并关闭旧实例，本次不支持滚动迁移。从 v3.69.0 或更早版本升级还需查看 [RC.1 升级须知](https://github.com/zyycn/codex-proxy-rs/releases/tag/v3.70.0-rc.1#升级须知)
- 调用运行设置更新接口的客户端和插件需补齐 `maxRpmPerAccount` 与 `openaiRequestSettings.correlationScope`，建议先读取当前设置再提交
- 中间件插件需升级到 `middleware` v7 并适配 `account_relation`，旧版中间件无法加载
