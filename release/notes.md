# v3.71.0

## 新增功能

- 管理 API 和插件 SDK 可查 OpenAI 订阅、付款逾期及宽限截止时间，无需读取个人资料
- `POST /api/admin/queues` 支持批量查询账号和 Client Key 的实时排队数与并发占用
- 集群可由服务网格提供 Gateway 间双向 TLS，默认仍由 CPR 提供
- 原生中继支持在线轮换 CA、证书链与私钥，不影响已有连接

## 优化改进

- 插件目录支持搜索、筛选、分页，版本列表按需加载
- 降低 Responses 长对话的内存占用
- Linux amd64、arm64 网关默认启用 jemalloc，加快空闲内存回收

## 问题修复

- 修复单账号版本提示引发的 Codex 模型列表反复刷新及并发新建对话延迟
- 上游 WS 拒绝自动补入的 `previous_response_id` 时，可安全重试的 HTTP 流由原账号重发一次完整输入
- OpenAI 周额度提前重置后，迟到的旧读数不再虚增日用量，避免提前下班
- AGY 桌面端经 Gateway 使用 OAuth 上游时，按有效轨迹标签补齐会话及 Cloud Code 请求标识

## 升级须知

- 原生中继须核验证书链、有效期、双向用途及域名 `cpr-gateway.internal`，**校验失败将阻止 Gateway 启动**
- 启用 `CPR_GATEWAY_RELAY_MODE=mesh` 前，网格须强制双向 TLS，仅允许同一部署的 Gateway 互连，禁止绕过网格直连
- 切换前**停流并排空所有 Gateway**，回退 `native` 前备好中继证书
- 统一切换所有 Gateway 并重启，验证跨节点续接后恢复流量
- **语音听写将原始文件名、提示词及全部表单字段发给上游**，调用 `/v1/audio/transcriptions` 前请脱敏
- 听写按响应 `Content-Type` 解析，指定纯文本或流式输出仍可能收到 JSON
- 插件受管 WebSocket 单条发送上限改随 `responsesMaxDecompressedBodyBytes`，低于原上限 8 MiB 时请核对消息大小
- 插件 SDK 订阅对象的 `upstream` 可能含账号及订阅标识，勿完整记录或展示
- OpenAI 排班忽略缺少重置时间的旧周额度记录，升级当天可能少计此前用量
- Linux 网关 Rust 堆回收参数由 `GLIBC_TUNABLES` 改用 `_RJEM_MALLOC_CONF`
