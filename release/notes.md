# v3.71.0

## 新增功能

- 管理 API 和插件 SDK 可单独查询 OpenAI 账号的订阅、付款逾期状态和宽限截止时间，无需读取个人资料
- 管理 API 新增 `POST /api/admin/queues`，可批量查询账号和 Client Key 的实时排队数与并发占用数
- 集群可将 Gateway 间的双向 TLS 交给服务网格，默认仍由 CPR 提供
- 原生中继支持在线轮换 CA、证书链和私钥，已建立的连接不受影响

## 优化改进

- 插件目录支持搜索、筛选和分页，打开插件详情中的「版本」时按需加载版本列表
- 处理较长的 Responses 对话时，网关减少了请求正文的复制，降低内存占用
- Linux amd64 和 arm64 网关默认启用 jemalloc，加快空闲内存回收

## 问题修复

- 修复 Codex 客户端因单个账号的模型版本提示反复刷新模型列表、并发新建对话等待过久的问题
- 上游 WebSocket 明确拒绝网关自动补入的 `previous_response_id` 时，可安全重试的 HTTP 流式请求会用原账号重发一次本轮完整输入
- OpenAI 周额度提前重置后，旧连接迟到的读数不再虚增当天消耗，避免账号提前下班
- AGY 桌面端通过 Gateway 使用 OAuth 上游时，网关按有效轨迹标签补齐会话标识和 Cloud Code 请求标识

## 升级须知

- 使用原生中继的集群请在升级前核对证书链、有效期、双向用途和域名 `cpr-gateway.internal`，**校验失败会导致 Gateway 无法启动**
- 启用 `CPR_GATEWAY_RELAY_MODE=mesh` 前，请在网格内强制双向 TLS，仅允许同一部署的 Gateway 互连并阻止绕过网格直连
- 切换中继模式前须**停流并排空所有 Gateway**，回退到 `native` 前还需备好中继证书
- 统一修改所有 Gateway 的中继模式并重启，验证跨节点续接后再恢复流量
- **语音听写会将原始文件名、提示词和全部表单字段发给上游**，调用 `/v1/audio/transcriptions` 前请移除不必要的敏感信息
- 听写客户端请按上游返回的 `Content-Type` 解析成功响应，即使指定纯文本或流式输出也可能收到 JSON
- 插件受管 WebSocket 单条发送上限改为跟随 `responsesMaxDecompressedBodyBytes`，若设置低于原上限 8 MiB，请检查消息大小以免发送失败
- 插件 SDK 返回的订阅对象中，`upstream` 可能包含账号和订阅标识，请勿完整记录或展示
- OpenAI 账号排班不再沿用缺少重置时间的旧周额度记录，升级当天可能少计此前的消耗
- 若曾用 `GLIBC_TUNABLES` 调节 Linux 网关的 Rust 堆，请改用 `_RJEM_MALLOC_CONF` 自定义回收策略
