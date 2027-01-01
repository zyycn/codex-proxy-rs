# 受管上游适配器

[返回 SDK](../README.md) · [清单声明](manifest.md#扩展项简写) · [能力与回调](capabilities.md)

`upstream_adapter` v5 仅处理内置 `openai` / `xai` 生成请求，独立图像和压缩走原生实现。插件管 Base URL、路径、编解码，宿主管身份、ACL、选号、租约、凭据、代理、重试及账本。仅改报文用[中间件](capabilities.md#洋葱中间件)。需要独立的平台身份、账号和目录时使用 [Provider v1](providers.md)

## 声明与绑定

1. 声明 `upstream_adapter`、版本 `5` 及匹配的 `inputFormats` / `outputFormats`。清单规范化时自动生成 `upstream` 阶段
2. 用 `PluginBuilder::upstream_adapter(registration, handler)` 绑定声明和执行处理器。也可通过 `on` 分别注册 `methods::UPSTREAM_ADAPTER_REGISTER` 与 `methods::UPSTREAM_ADAPTER_EXECUTE`
3. 返回 `UpstreamAdapterRegistration`，每实例最多 16 个适配器，注册 JSON ≤ 64 KiB

| 字段 | 含义 |
| --- | --- |
| `id` | 插件提供的适配器标识，不是 Provider 或账号类型 |
| `provider` | `openai` 或 `xai` |
| `base_url` | 解析请求目标的基址，路径拼接遵循 URL join 规则 |
| `paths` | 请求路径与 `inference` 或 `auxiliary` 用途的对应关系 |
| `authentication_kinds` | 可使用的现有认证类型，宿主复核已选账号 |
| `transport` | `http_json`、`http_sse` 或 `websocket` |
| `protocol` | 入站生成请求与适配完成后的客户端 wire 必须使用此协议。插件自行编解码实际业务上游的协议 |
| `models` | 公开请求模型的精确匹配，空集合沿用绑定范围 |
| `account_ids` | 上游账号 ID 范围，必填；空数组匹配所有账号 |

- **范围**　每实例一个 `upstream` 绑定，故障策略 `reject`。Key、账号组、Provider、模型限定范围，`account_ids` 只能收窄
- **新模型**　用同实例 `model_catalog` 关联 `adapter_id`，静态账号范围不能为空。[目录项](capabilities.md#模型目录)继承 Provider 及生成协议
- **匹配**　每账号按发布顺序取首个匹配项，忽略后续声明。未匹配走原生，命中不可用则拒绝
- **租约**　领取前排除适配器不可用或认证不兼容的账号。xAI 原生编码不支持时只排除原生账号。按亲和与调度取得租约后，从同一发布代次解析适配器
- **维护**　先停依赖账号并排空请求。停用或卸载实例即移除绑定

## 执行与受管出站

首次消费冷流时宿主才调用插件。`TypedCall<UpstreamAdapterRequest>` 提供只读 Key、账号、凭据版本、模型、协议、Header 及续接投影。`call.payload` 为原始正文。原始账号凭据不进入插件输入。执行、受管 HTTP 和 WebSocket 握手均用[有序二元组](capabilities.md#网络)保留重复头及原始字节

`fast_mode` 是按选中账号及上游模型解析后的有效策略，取值为 `default`、`enabled`、`ultrafast` 或 `disabled`，请求设置的显式覆盖优先于分组策略。OpenAI 在 attempt 中间件之前将 Fast 设置应用到正文基线，
适配器收到经过 attempt 中间件处理的正文；attempt 中间件显式改写档位后，宿主不会在发送前再次应用 Fast 策略。
其他请求设置与 Key 作用域的覆盖规则见[模型请求与 attempt](capabilities.md#模型请求与-attempt)

### HTTP 请求与响应流

HTTP 请求使用 `call.host.upstream().http(request, body).await?`，返回 `HostHttpResponse`：

```rust,ignore
let response = call.host.upstream().http(UpstreamHttpRequest {
    method: "POST".into(), path: "responses".into(), query: vec![], headers: vec![],
}, encode_request(&call.payload)?).await?;
let status = response.status;
let mut body = response.body;
while let Some(bytes) = body.read().await? {
    // 分段不等于 SSE 事件；插件按自己的上游协议增量解码。
    decode_upstream(status, bytes)?;
}
```

正文每次 `read` 至多 64 KiB，SDK 按需读取并管理流 ID。JSON 可用 `collect(maximum_bytes)`，SSE 须跨读取块增量解析。
显式 `close`、收集超限或父调用结束、取消时释放正文。HTTP 版本、字节头及 trailers 见[网络](capabilities.md#网络)

### WebSocket 连接

WebSocket 使用 `call.host.upstream().websocket(request).await?`，返回
`UpstreamWebSocketUpgrade::Connected { http_version, headers, connection }` 或 `Rejected { status, http_version, headers, body, trailers }`。
- **握手**　拒绝保留 HTTP 状态、正文与 trailers。复用返回首次握手版本与响应头。SDK 底层用 `host.upstream.*`
- **收发**　`send(kind, body)`、`read()` 可并行，支持完整文本及二进制消息。等待输出时可发控制消息，依赖前序结果须等 `send` 完成。宿主处理 Ping/Pong
- **顺序**　宿主按到达顺序交付。仅限一个读取者，取消等待后再次 `read()` 续接同次接收
- **关闭**　`close()` 唤醒在途操作并释放连接，并发 `close` 共用结果。读取超时或连接错误也会关闭
- **大小**　每次发送按完整消息字节核对[本轮预算](../../../../../docs/api.md#请求解压上限)，文本按 UTF-8。大消息分帧但保留边界。适配器解释握手头及更小的业务限制。接收限制独立于发送及[事件编码预算](#失败与重试)

| 触发条件 | `PluginFault.code` | `details.reason` | 处理 |
| --- | --- | --- | --- |
| 发送超过本轮请求预算 | `invalid_input` | `websocket_message_too_large` | 本条未写入，连接保留 |
| 接收单帧超过 16 MiB | `capacity` | `websocket_frame_too_large` | 关闭连接 |
| 接收单条消息重组后超过 64 MiB | `capacity` | `websocket_message_too_large` | 关闭连接 |
| 接收队列已达 1024 条或再入队将超过 64 MiB，等待 1 秒仍无足够空间 | `capacity` | `websocket_queue_full` | 关闭连接 |

帧或消息超限时，`details.actual_bytes` 和 `details.limit_bytes` 分别给出实测与上限。队列满则保留当前消息，暂停读取至腾出空间。接收失败时先按序交付已入队完整消息，随后 `read()` 报错

`not_sent` 只指发送前拒绝的本条消息，不撤销握手、先前发送等副作用。接收超限不能推定上游未执行

```rust,ignore
let (message, ()) = tokio::try_join!(
    connection.read(),
    connection.send(WebSocketMessageKind::Text, control_message),
)?;
```

### 认证、路径与代理

- 宿主注入所选账号认证，插件显式同名头优先。使用账号绑定代理，未绑定走部署默认出口。代理失败即失败，不自动跟随重定向
- 可传 `base_url` 相对路径或完整 HTTP(S) URL。`paths` 精确匹配传入字符串，默认 `inference`，WebSocket 握手仅限此用途。附件上传等须声明 `auxiliary`，计入副作用并影响重放资格

## 事件、结算和续接

返回 `TypedReply<Empty>` 的有界 `ResponseStream`。各块用 `UpstreamAdapterEvent::encode()` 编码，依次报告开始、内容、工具、用量及唯一结束。可另附 JSON、SSE 或 WebSocket 原始 wire

`WirePayload::RawSse` 的 `frame` 与 `WirePayload::Json` 的 `raw_sse` 只接受单个完整 UTF-8 SSE 帧。随 JSON 提供时，事件名、ID、重试值及解码数据须与上报字段一致

### 失败与重试

`UpstreamFailure` 按上游原值填写 `status`、`code`、可选 `error_type` 和 `message`，缺失类型留空。整事件共用 8 MiB。流内状态不得取成功握手值或从业务码推导。发送状态以宿主观测为准，不得降为未发送

仅同时满足以下条件，宿主才为 HTTP 429 提供有限重放证明

1. 唯一一次受管 `inference` HTTP 明确返回 429。插件报告 `rate_limited` 及 `status: 429`。HTTP 200 流内错误、WebSocket 拒绝及其他状态不适用
2. 失败前和失败事件均无业务事实、wire 或续接材料
3. 无并发、辅助请求、其他宿主能力调用、回调失败或取消。日志、观测事件及该 HTTP 读流与关流除外

调用结束先撤回调、收资源、封存未完成发送，再交 Core。状态仍为 `sent`。Core 复核续接归属、副作用、交付和重试预算，不保证换号或宿主外操作可重放

初始 RPC 回复默认 120 秒。持续接收和解析放入返回流，遵守模型请求期限。受管 HTTP 正文逐次读取计时，超时、取消或流结束即回收

### 用量与观测

用量报 `Usage`，内置 Provider 按冻结的上游模型与价格计费，回显模型不改计价。`observation.service_tier` 取最新回显，允许终态确定。OpenAI 仍按请求策略计费。用量或价格未知时保留未知状态。宿主确认 RPC 正常结束才发布完成事实，插件不能独立结算或换号

`UpstreamAdapterEvent.observation` 接受 `ResponseObservation`，含 HTTP 版本、状态、请求 ID、回显模型、服务档位、字节头、Provider JSON 及 `ResponseTimings`。独立观测及失败事件均可附带。同次执行只覆盖已给字段，空头保留原值

| 字段 | 约束 |
| --- | --- |
| `client_headers` | 同[入口快照](capabilities.md#请求上下文)的 `MiddlewareHeader` 列表 |
| `transport` | 与注册传输一致 |
| `provider_metadata` | JSON 对象文本 ≤ 32 KiB。无效或过大沿用上次有效值，不影响响应及用量 |
| `ExecutionEvent.host` | 只读，不回写费用、发送状态或续接 |
| `first_*_ms` | 从 Core 请求开始计时，含排队与重试。自行计时对齐调用前已耗的 `request_elapsed_ms` |
| 缺省计时 | Runtime 记录首事件及首个非空正文、推理或工具增量。开始、心跳及空增量不算首输出。显式报告优先 |
| `upstream_response_ms`、`upstream_api_overhead_ms`、`upstream_engine_ms` | 仅原始上游计时，无来源留空。总耗时、速率及费用由宿主计算 |

### 续接与连接回收

成功终态可附带 `UpstreamContinuation`，包含上游响应 ID、不超过 32 KiB 的私有续接材料和作用域：

- `persisted`：续接材料随宿主会话保存，仍受实例、代次、Key、账号和凭据版本限制
- `connection_local`：还必须保有本次已建立的 WebSocket；宿主在成功终态后保存同一连接，续接时独占取回

代次取插件进程握手身份，配置未变且跨发布复用实例时不变。连接状态不得跨账号、Key、凭据版本、进程或代次。失效拒绝续接，不能用新连接冒充

- **保留**　每适配器代次最多 64 条闲置连接，期限 30 分钟，不占前轮账号租约
- **心跳**　每 25 秒尝试 Ping，业务写入时可跳过。匹配 Pong 超过 10 秒未到则关闭，队列满暂停读取期间不计时。心跳不延长闲置期限
- **断线**　释放连接，原期限内保留一次性失效记录，共用容量。满时优先淘汰最早到期记录。过期、淘汰、已取回或归属不符的句柄在调用前拒绝
- **取回**　遇失效记录或取回后断线，`host.upstream().websocket(request)` 或 `send()` 返回 `rejected`，`details.reason` 为 `continuation_connection_unavailable`。重复打开不建新连接。检查后仍可能断线

1. 仅在上述错误的 `send_state` 为 `not_sent`、本轮没有其他未决发送或已发生的副作用，且持有完整输入时，适配器才可在本轮放弃增量重新发起。已发送或结果不确定时不要重放
2. 连接对象仍可用时调用 `connection.close().await?`。打开失败或对象已读到 EOF 时调用 `call.host.upstream().close_websocket().await?`。两者都释放本轮连接并放弃旧续接，重复释放空连接无副作用
3. 丢弃旧连接对象、旧响应 ID 和连接内状态。重新调用 `host.upstream().websocket(request)` 后按新握手结果发送完整请求。宿主不补全历史或自动重发

普通成功、错误、取消与退出释放未保留连接
