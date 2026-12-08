# v3.63.0

## 新增功能

- 账号和分组支持每日排班、跨夜班次和按日额度提前下班，可选择下班后保留旧会话或在下次请求时重新分配账号
- Antigravity OAuth 账号可选择定时刷新或零主动探测，默认定时刷新；关闭后新账号仍会查询一次额度和模型目录，后续可手动刷新
- 账号额度详情同时显示重置倒计时和准确时间，管理 API 通过 `resetAt` 返回重置时间

## 优化改进

- 加快用量记录筛选、共享分组的 Key 列表和账号排序查询，缩短批量写入用量记录与迁移插件状态时的数据库事务
- Antigravity 按模型额度组调度，一个组耗尽后其他组仍可接单，整号因额度耗尽暂停后在首个组恢复时重新接单

## 问题修复

- OpenAI OAuth 账号在令牌到期前收到 401 时可自动续期，并发写入 Cookie 或处理较早请求的成功响应时可保留新令牌与最新失败记录
- 已认证的普通 Responses 请求在 HTTP 请求头和 WebSocket 握手中携带与正文一致的安装 ID
- Chat 转 Responses 时，缺少 ID 和名称的工具结果可按顺序匹配紧邻的助手工具调用
- 通过 Antigravity OAuth 使用 Gemini Chat 时，沿用同一会话 ID 并回传完整历史可在同一网关进程内补回匹配的思考签名
- 修复 Antigravity 桌面版下载地址重定向导致的检查失败，同一版本发布新构建时重新核验安装包
- 模型发现和路由按当前 Key 的账号能力筛选，GenAI 目录可显示仅支持 `countTokens` 的模型
- 修正从 models.dev 导入的音频输入价格和长上下文计价阈值，插件打包时可发现资源路径大小写重名及文件与目录冲突
- 升级后端 JSON 解析依赖，修复 RUSTSEC-2026-0649 和 RUSTSEC-2026-0650

## 升级须知

- v3.62.0 和 v3.62.1-rc.1 至 rc.5 均可直接升级
- 从 v3.62.1-rc.2 升级时，Antigravity OAuth 查询策略恢复为默认定时刷新；曾关闭主动探测的用户需重新选择，管理 API 和插件应使用 `providerSettings.antigravity.backgroundRefresh` 修改策略
- 源码部署若已执行未发行的 `0054_account_schedules.sql` 或 `0055_antigravity_background_refresh.sql`，直接升级会触发 SQLx 迁移校验失败
