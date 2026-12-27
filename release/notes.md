# v3.70.0

## 新增功能

- 支持[多节点部署](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0/deploy/cluster.md)，可分别扩容 Gateway 和 Worker
- 同一把 Client Key 可按功能分流到不同[账号分组](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0/docs/api.md#分组功能权限)，例如生图走 A 组、声音生成走 B 组
- 可用 ChatGPT OAuth 账号调用 [`/v1/audio/transcriptions`](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0/docs/api.md#语音听写) 将录音转为文字，完整表单默认上限为 64 MiB
- 可限制每个账号最近 60 秒内的请求次数，支持全局默认值和单账号调整，默认不限
- OpenAI 默认按账号隔离会话标识和缓存键。开启「跨账号沿用」后，同一把 Client Key 换号时保留原值，上游可据此关联不同账号的请求
- 账号列表支持按点击表头的顺序进行多列排序
- 插件可将业务备份归档上传到自定义存储

## 优化改进

- 缩短大账号池的选号和排队时间，加快用量记录翻页与并发曲线查询
- 减少 OpenAI 长对话和流式响应的重复解析
- 新请求的诊断不再计算正文指纹，降低了大请求的处理开销，也无法再比较历史输入前缀
- Antigravity 账号列表可查看受限的模型组和预计恢复时间，其他可用组仍可接收请求
- 刷新账号列表时保留筛选条件，刷新请求记录时保留当前列表

## 问题修复

- 修复同一 OpenAI 会话并发提交完整历史时，因原 WebSocket 忙碌而过早回退到 HTTP 的问题
- 修复严格亲和下主账号额度暂停时，子线程直接返回 403 的问题
- 修复包含大图片的 OpenAI 请求因正文过大而无法应用隐私规则的问题
- 修复请求取消后排队名额未及时释放的问题
- 修复单个 Key 结算失败阻塞其他 Key 的问题
- 修复导入用量记录后部分时段重复统计或遗漏 Token 的问题
- 修复 Antigravity 额度重置后仍计入上一周期用量的问题

## 升级须知

- **从 v3.70.0-rc.2 或更早版本升级时，请先备份数据库、停止流量并关闭旧实例**。本批迁移不支持滚动升级，回退旧版需恢复对应备份
- **宿主仅支持 RPC v9，旧版插件无法加载**。升级前请让插件作者用[新版 SDK](https://github.com/zyycn/codex-proxy-rs/blob/v3.70.0/backend/crates/gateway-plugin/sdk/README.md#帧与会话)重新构建并用同版 CLI 打包，中间件还需适配 `middleware` v7 的 `account_relation`
- 请复查绑定多个分组的 Key。要对整把 Key 禁用生图或协作子代理，需在所有绑定分组中关闭
- 声音生成、视频理解、语音通话和听写默认开启。无模型的 MCP 工具和文件操作不再受模型白名单限制，需限制时请在分组中关闭对应权限
- 调用运行设置更新接口时需补齐 `maxRpmPerAccount` 和 `openaiRequestSettings.correlationScope`，建议先读取当前设置再提交
- 旧版导入的 OpenAI FedRAMP 个人访问令牌（PAT）需重新导入才能补齐路由标记
- Redis 现会短期保存 OpenAI 账号的 Cloudflare Cookie，请限制 Redis 和持久化文件的访问权限
