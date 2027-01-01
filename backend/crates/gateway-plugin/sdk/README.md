# Gateway Plugin SDK

Rust 插件只需依赖 `gateway-plugin-sdk`。SDK `0.1.0` 处于实验阶段，独立于网关发版。清单、进程协议和能力分别版本化，插件可用能力取决于宿主支持、清单声明与实际注册

| 开发任务 | 入口 |
| --- | --- |
| 编写插件 | [检查与测试工程](../../../apps/plugin-cli/README.md#静态检查) · [Workbench 示例](https://github.com/zyycn/codex-proxy-plugins/blob/main/examples/workbench/README.md) · [清单](docs/manifest.md) · [能力与回调](docs/capabilities.md) · [AI 协作](../../../../.agents/skills/cpr-plugin-dev/SKILL.md) |
| 调用宿主 | [按领域查找方法](docs/capabilities.md#宿主资源回调) · [管理接口与队列](docs/capabilities.md#调用宿主管理接口) · [公开服务](docs/capabilities.md#公开服务) |
| 参与账号调度 | [声明能力](docs/manifest.md#扩展项简写) · [候选与调度规则](docs/capabilities.md#账号调度) |
| 接入独立平台 | [注册 Provider](docs/providers.md#注册平台) · [自定义端点](docs/providers.md#自定义端点) · [管理账号和目录](docs/providers.md#管理账号和目录) · [执行请求](docs/providers.md#执行请求) |
| 处理并发与通信 | [并发与期限](#并发与期限) · [声明调用预算](#声明调用预算) · [帧与会话](#帧与会话) |
| 打包与部署 | [CLI 打包](../../../apps/plugin-cli/README.md#打包) → [安装并启用](../../../../docs/plugins.md#安装) → [确认运行状态](../../../../docs/plugins.md#确认运行状态) |
| 修改 SDK | [新增宿主操作](#新增宿主操作) · [生成服务合同](#生成服务合同) · [验证命令](#验证命令) · [与独立插件联调](../../../../docs/development.md#本地-sdk-验证) |

宿主从[标准扩展点](docs/capabilities.md#能力与方法)调用插件。插件通过当前调用的 `host` 使用[宿主服务](docs/capabilities.md#宿主资源回调)。处理器返回有效决定才能继续相应策略链，插件故障不会触发自动委托

## 模块与依赖

| 入口 | 职责 |
| --- | --- |
| 根门面 | 清单、能力声明、挂载方式、调用上下文、消息与帧、公开错误 |
| `call::frontend_authentication` | 数据面认证信封、认证器标识与外部 principal 结果 |
| `call::model` | 宿主模型调用的 canonical 事实、原生 wire 与有界事件编解码 |
| `call::middleware` | HTTP、WebSocket 消息、公开服务、模型请求、attempt 与上游出站准备的洋葱调用、单次 next 与惰性正文合同 |
| `call::services` | 公开服务的类型化操作、输入输出及错误合同，`usage` 提供[用量查询、维护与计价](docs/usage-data.md) |
| `call::upstream_adapter` | 内置 OpenAI / xAI 的[受管上游适配器](docs/upstream-adapters.md)注册、执行、出站与续接合同 |
| `call::provider` | [独立 Provider](docs/providers.md) 的平台注册、模型目录、账号管理、标准模型执行及 HTTP 与 WebSocket 端点合同 |
| `call::policy` | 模型路由、账号调度与重试决策合同 |
| `call::catalog` | 直接指向上游模型的别名，以及由同实例适配器提供的模型，见[模型目录](docs/capabilities.md#模型目录) |
| `call::data` | 账号事实、当前额度与历史额度观测 |
| `call::queues` | 账号与 Client Key 的实时队列查询和计数快照 |
| `call::observation` | 请求完成、用量、费用与实际上游 WebSocket 响应事件的统一观察合同 |
| `call::host` | 账号、私有状态、[业务归档](docs/capabilities.md#业务归档)、受管 HTTP、模型、亲和、日志及调用内流的宿主回调合同 |
| `call::management` | 管理 API、页面与资源声明、公开回调，以及 CLI 命令与待保存账号 |
| `client` | 通过 `io` feature 开启的 `PluginBuilder`、会话、中间件、`HostClient` 和异步帧收发 |

```rust
use gateway_plugin_sdk::{Frame, Message, PluginFault};
use gateway_plugin_sdk::call::{host::ModelEventBatch, model::ExecutionEvent};
// 需要 Cargo 依赖声明启用 features = ["io"]。
use gateway_plugin_sdk::client::{read_frame, write_frame};
```

默认 feature 不引入异步运行时。启用 `io` 后，用 `PluginBuilder` 按清单组合处理器，再交给 `PluginSession::run` 管理握手、父调用关联、回调、流控、取消和关闭。仅实现中间件时也可使用 `MiddlewarePlugin`。参见[类型化作者入口](docs/capabilities.md#类型化作者入口)和[洋葱中间件](docs/capabilities.md#洋葱中间件)。

`call.host` 是当前父调用的 `HostClient`。通过 `call.host.accounts().facts(query)` 查询账号、`call.host.settings().load()` 读取设置、`call.host.queues().snapshot(query)` 查看队列。其他操作见[宿主资源回调](docs/capabilities.md#宿主资源回调)。底层入口为 `call` 和 `service`

`ResponseStream::channel` 提供有界流生产入口，`ResponseStream::pull` 按消费进度驱动生产者。插件程序自行选择运行时和启动入口。
`SessionConfig.maximum_stream_chunk_bytes` 默认 1 MiB，决定单个传输分片的最大字节数。
SDK 按宿主授予的信用切分大事件，插件按完整事件生产和消费。不同能力的业务限制见[能力合同](docs/capabilities.md)
模型请求中间件默认接收完整正文，内存占用随正文增长。`request` 和 `attempt` 可按阶段省略正文，WebSocket 可只订阅指定下行错误，见[清单](docs/manifest.md#扩展项简写)。HTTP 与下游 WebSocket 中间件使用惰性正文句柄，透传不复制正文

## 通信边界

```mermaid
sequenceDiagram
  participant H as 宿主 Runtime
  participant P as 插件会话
  H->>P: Hello
  P-->>H: Ready（相同 incarnation、所需预算声明）
  H->>P: 注册能力，核对清单
  P-->>H: 注册结果
  H->>P: Call（ID、上下文、载荷）
  opt 父处理等待宿主回调
    P->>H: 回调（关联父调用 ID）
    P->>H: Suspend（父处理 Pending）
    H-->>P: 回调结果
    P->>H: Resume
    H-->>P: Resumed（取得执行名额）
    P->>H: CallbackConsumed
  end
  P-->>H: 结果或错误；流以 End 结束
```

### 并发与期限

每个宿主插件会话默认允许 64 个执行中的 RPC 调用、64 个初次排队调用和 256 个总在途上下文。
初次排队和恢复排队各限 30 秒。恢复等待占总在途名额，不占初次排队名额

宿主和 SDK 分别通过 `RpcLimits.maximum_queued_payload_bytes` 和 `SessionConfig.maximum_queued_payload_bytes` 设置每个会话的待写数据预算，默认各 16 MiB。
宿主对 `Call` 计量。SDK 对 `Callback`、插件处理函数返回的首个结果或错误、`Stream` 分片计量。每帧按实际编码的上下文、参数和二进制段计算。
宿主在分配调用编号前按最长编号预留字节，入队时归还差额。启用分片且总预算至少为两片时，从中为短调用预留 1/16，最少一片、最多 1 MiB。载荷上界不超过一片的调用走这份额度，其余调用共享剩余额度，最多 16 MiB。
单帧超过所属额度时独占该额度，写完或丢弃后归还。取消、信用、`End` 和宿主发回的回调结果不等待这份字节额度。
上述预算不包含编码前的输入、等待取得额度的帧、共享切片对应的完整缓冲区或已经交付的结果

SDK 只在父处理 future 返回 `Pending` 后报告挂起，Runtime 随即归还执行名额。
收到唤醒后，SDK 请求恢复，取得授权才继续驱动父任务；并行回调只完成一个也遵守这一边界。
等待普通回调及其恢复排队继续计入处理预算；只有父任务挂起且驻留回调全部为 `next` 时暂停预算。
外部取消、请求期限和排队上限独立生效，调度不保证插件自行创建的线程、任务或锁能够推进

插件侧 `SessionConfig.maximum_calls` 默认 256，限制包含下游等待和响应流在内的在途调用。
SDK 和宿主的 `maximum_callbacks` 默认 320、最大 512，统一限制全部宿主回调，包含已返回但尚未消费的结果。
取消或丢弃回调 future 会通知宿主回收该回调。宿主在回调登记撤销且处理任务析构后才归还名额。已经发出的业务操作可能无法撤销，宿主不会自动重试或补偿。
已返回响应头的流继续占用总在途预算，不占首结果执行名额，由正文或连接的 owner 管理真实寿命

取消控制帧的发送排队与确认等待分别使用宿主排队期限，默认各 30 秒；确认期限从控制帧完整写出后开始计算。
发送排队或确认超时会终止该插件会话并回收在途调用，运行日志区分这两个阶段

实际容量由宿主预算与 SDK 会话配置共同限制，较小的插件侧上限会提前拒绝新调用。
达到容量或等待上限时，中间件返回过载错误；HTTP 响应为 503（`middleware_capacity_unavailable`），
不跳过插件或重放请求。调整 SDK 会话配置需重新构建插件包，容量应结合插件耗时、正文和响应流的资源占用评估

### 声明调用预算

插件在 `PluginSession::accept` 后、`run` 前通过 `set_call_budgets` 声明各阶段所需的毫秒预算，可读取
`session.handshake().configuration`，由自身配置决定模型、批量任务等场景的时长

```rust,no_run
use gateway_plugin_sdk::{CallBudgets, Stage};
use gateway_plugin_sdk::client::{PluginHandler, PluginSession, SessionConfig, SessionError};

# async fn configure<R, W, H>(reader: R, writer: W, handler: H) -> Result<(), SessionError>
# where R: tokio::io::AsyncRead + Unpin + Send + 'static,
# W: tokio::io::AsyncWrite + Unpin + Send + 'static, H: PluginHandler {
let mut session = PluginSession::accept(reader, writer, SessionConfig::default()).await?;
let maintenance_ms = session.handshake().configuration["maintenanceBudgetMs"]
    .as_u64()
    .unwrap_or(600_000);
session.set_call_budgets(CallBudgets::from([
    (Stage::Maintenance, maintenance_ms),
    (Stage::CommandLine, 1_800_000),
]))?;
session.run(handler).await?;
# Ok(())
# }
```

未声明的阶段使用协议默认值，默认表由 SDK 集中维护，宿主与插件使用同一份合同。
默认值不限制插件显式声明的最大时长

| 阶段 | 默认预算 |
| --- | ---: |
| `registration` | 5 秒 |
| `configuration`、`authentication` | 30 秒 |
| `routing`、`scheduling`、`retry`、`observation` | 2 秒 |
| `maintenance`、`management`、`public_management`、`command_line` | 120 秒 |
| `http`、`service`、`websocket`、`request`、`attempt`、`outbound`、`upstream` | 120 秒 |

`Ready.call_budgets` 携带显式声明，双方按相同规则解析并冻结该会话预算。预算必须为正的有限毫秒值，
不接受零值、数值溢出和平台无法表示的期限。修改声明需要创建新会话，不支持调用中无限续期

每次 `CallContext.timeout_ms` 是该调用的初始处理预算，外部剩余期限较短时可以小于会话预算。
`call.host.remaining_budget()` 读取共享期限中的剩余值，正确反映 `next` 暂停；资源流 owner 接管寿命后返回 `None`。
普通模型和网络回调消耗父调用剩余预算，不会重置预算。请求总期限、网络操作期限、停用和取消仍独立生效，
声明长预算不保证模型必然完成，也不提供跨宿主重启恢复；检查点和业务幂等由插件维护

宿主关闭使用独立宽限并取消未完成调用，不等待插件处理预算耗尽。
注册与配置迁移位于实例准备链路，其实际耗时仍会影响宿主启动和实例就绪

### 帧与会话

普通调用受 `CallContext.timeout_ms` 限制。对标记为 `resource_stream` 的调用，初始期限只到首个流式结果成功返回。
其后的正文、会话及回调由资源终态或取消回收，仍受并发容量、Credit 和父调用约束

RPC v9 按顺序传输大端 `u32` 帧头长度、大端 `u64` 载荷长度、JSON 帧头和载荷。
`FrameHeader` 只记录消息类别、调用关联、方法、分段长度及调度或握手控制字段，编码后限 1 至 65,536 字节。
接收方校验声明的分段长度后按进度分配内存。普通调用和回调的正文总量由各业务合同决定，单次 I/O 最多 256 KiB

| 消息 | 载荷顺序 |
| --- | --- |
| `Hello` | `data_bytes` 字节的完整 `Handshake` JSON，包含配置和全部贡献声明 |
| `Call` | `context_bytes` 字节的完整 `CallContext` JSON、`data_bytes` 字节的参数 JSON、原始正文 |
| `Callback`、`Result` | `data_bytes` 字节的参数或结果 JSON、原始正文 |
| `Error`、失败的 `End` | `data_bytes` 字节的错误 JSON，随后按需附加上游响应字节 |
| `Stream` | 单个非空二进制分片 |
| 成功的 `End` | `data_bytes` 为 0，载荷为空 |
| 其他控制消息 | 载荷为空 |

**可选的 Call 正文分片**　`PluginSession` 自动处理协商。插件处理器一次收到完整请求。自定义协议实现直接回复 `Ready` 时，宿主使用完整帧

1. 宿主清空子进程环境后，单独传入 `CPR_RPC_CALL_CHUNK_V1`，值为十进制字节数。`RpcLimits.call_chunk_bytes` 默认 128 KiB，可选 16、64、128、256 KiB，设为 0 时省略提议
2. SDK 仅在识别提议时，在 `Ready` 前写入四字节 ASCII `CMX1` 和大端 `u32` 原值。未提议却确认或确认值不同会使握手失败。`Hello` 和 `Ready` 字段保持不变
3. 协商成功后，只有宿主发出的 `Call` 二进制正文可以分片。首片保留原帧头和完整载荷长度，写完上下文和参数后追加至多一片正文。续片由大端 `u32` 零、大端 `u64` 调用 ID 和正文组成。每次正文恰好写入剩余字节数和协商值中的较小值
4. 宿主按递增奇数 ID 发送首片。每片结束后优先发送控制消息。有待续写的调用时，最多连续启动四个新调用，再轮流续写大请求。SDK 按首片检查 ID，最多保留 256 个未完成调用，其声明的正文合计不超过 16 MiB，超过时仅允许一条独占。其他完整短调用仍可先交付
5. 宿主只在最后一片写完后发送初始 `Credit`。中途收到 `Cancel` 时，SDK 丢弃对应的部分正文并返回 `Cancelled`。未知或已撤销的续片、重复首片、提前发来的信用或恢复授权都会终止会话。未分片的 JSON 和反向调用仍按完整帧传输

入口快照、中间件、受管 HTTP、独立 Provider 和受管上游适配器的字节型头值在 JSON 中使用标准带填充的 Base64 字符串。
具名头保留 `{name, value}`，二元组保留 `[name, value]`，追加操作和尾部头使用相同编码。顺序、重复项和非 UTF-8 字节原样保留，Rust 字节值类型为 `Vec<u8>`。
错误 JSON 保存 `code`、`send_state`、`http_status`、`message` 和可选的 `details`。
有原始响应时，`response` 描述状态码 `status`、可空的 `content_type_bytes`、有序的 `headers[{name, value_bytes}]` 和 `body_bytes`。
其后的二进制段依次为 Content-Type、各头值和正文，SDK 还原为 `PluginFault.response`。
各段 JSON 最多嵌套 127 层对象或数组，收发双方执行相同检查。
错误对象占一层，`details` 超过剩余深度时只省略详情，保留错误分类、消息、发送状态、HTTP 状态和响应

每个流的初始信用为 256 KiB 和 32 帧，两者须同时满足。一个逻辑事件最多 16 MiB，具体业务可规定更小的上限。
`Stream.sequence` 从 0 开始逐分片递增，`more = true` 表示下一片属于同一事件。
宿主在消费分片时补充信用，收到 `more = false` 才交付完整事件。
`RpcLimits.maximum_reassembly_bytes` 限制每个会话用于跨片重组的缓冲区总容量，默认 64 MiB。单片事件直接交付。
中断一次 `next()` 等待会保留已接收的分片和额度。交付、结束或丢弃流时释放额度。扩容遇到额度不足时，宿主以过载错误结束该调用，其他调用仍可继续。
半个事件后收到错误终态时丢弃残片并传递原始错误，收到成功终态则按协议错误处理。
序号不连续、越窗、超限、截断或分段不符都会终止会话

完整消息通过 `read_frame` 和 `write_frame` 读写。入队前用 `EncodedFrame::new` 编码并校验，
已有共享正文时可用 `EncodedFrame::from_parts` 传入 `bytes::Bytes`。写泵通过 `EncodedFrame::header` 关联消息类别和 ID，通过 `EncodedFrame::write` 复用编码结果。
宿主和 `PluginSession` 从握手起复用读写缓冲，每个完整帧或传输分片写完立即刷新。标准输出专用于协议帧，插件日志须写到其他位置。
编码帧只持有一份业务数据，二进制正文分段写入。仅做校验时可用 `validate_frame`
协议校验不会自动重试业务调用；部分读写中断后不能把当前位置当作新帧边界。
底层帧读写方法不是取消安全的；自行编排会话时，不能在 `select!` 的其他分支完成后
重建半途中的帧读写。`PluginSession` 会在处理调用完成通知时保留同一个读取 future，直到完整帧到达或会话关闭

调度控制消息中，`Suspend { id, epoch }` 归还执行名额，`Resume { id, epoch }`
请求同一轮恢复，宿主 `Resumed { id, epoch }` 授权后才能继续首结果前的处理。`epoch` 从 1 递增，
每次挂起与恢复严格配对。插件写泵在同一有界队列的前 64 帧中，优先发送其他调用的 `Suspend`、`Resume`、
`CallbackConsumed`、`Cancelled` 和成功 `End`，连续提前发送 8 帧后先发队首。已开始写入的帧不会被打断。
同一父调用严格按入队顺序写出，回调登记先于挂起和消费确认，取消确认不会越过对应的流分片或回调。
回调请求之间仍按全局编号递增，携带错误正文的终态不优先

`CallbackConsumed { id, parent_id }` 表示回调结果已消费或 future 已丢弃，宿主据此撤销登记并取消尚未完成的回调。
结果接收本身不恢复父任务、不释放驻留额度；父调用终结统一回收剩余回调。
取消、恢复授权和结果可能交错，终结后的消息不得重新打开调用

宿主只接受 RPC v9，插件须校验 `Hello` 的协议版本并遵守上述挂起、恢复和回调回收合同。
一次 `Call` 的结果、错误和流帧按 ID 关联；实例、代次、阶段、账号或资源 ID 用于关联调用和管理资源生命周期

需要定位延迟时，可在宿主的 DEBUG 事件中查看准入等待、调用编码、已占用额度及取消耗时。`plugin.rpc.outbound` 的 `budget_wait_us` 和 `order_wait_us` 分别记录字节额度等待、队列名额与编号等待。`plugin.rpc.write_started` 的 `queue_us` 记录入队到开始写首片的时间，每条实际开始传输的调用只记录一次。
SDK 的 TRACE 事件 `plugin.rpc.decode` 记录 JSON 数据段的字节数和解码耗时，`plugin.rpc.credit_wait` 记录信用不足时每次等待的耗时。调用方自行配置 `tracing` 订阅器

## 本地验证

以下命令面向宿主仓库中的 SDK 维护。独立插件的构建、安装与能力验收见[开发技能](../../../../.agents/skills/cpr-plugin-dev/SKILL.md)及所用示例

### 新增宿主操作

新增宿主操作时先按[宿主回调](../../../../docs/architecture.md#宿主回调)选择路径，复用 [HostClient 领域入口](src/client/domains.rs)

- 单次资源回调用 [`resource_methods!`](src/client/callback.rs) 声明输入、输出、方法名与编码方式。流、正文和句柄的读取与释放由所属客户端实现
- 类型化公开服务在 [`service_methods!`](src/client/services.rs) 中关联领域方法与 `Operation`，直接使用合同的输入输出类型
- 内部 HTTP 复用 `host.admin().dispatch(request)`。需要封装路由响应时参考[队列查询](src/client/queues.rs)

### 生成服务合同

设置、账号订阅与自动重置服务的 SDK 类型和操作由宿主领域类型及[操作声明](../../gateway-admin/src/public_service)生成，SDK 构建不依赖宿主源码。
修改宿主合同后，在仓库根目录更新生成文件；Admin 合同测试会检查生成结果是否同步：

```bash
CPR_UPDATE_SERVICE_CONTRACT=1 RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml -p gateway-admin --test main sdk_settings_contract_matches_host_declarations --locked
CPR_UPDATE_SERVICE_CONTRACT=1 RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml -p gateway-admin --test main sdk_accounts_contract_matches_host_declarations --locked
cargo +1.99.1 fmt --all --manifest-path backend/Cargo.toml
```

用量服务合同由 Admin 与 SDK 分别持有，`sdk_wire_types_match_host_contracts` 检查数值、明细、聚合、查询和计价类型一致性；修改合同需同步两侧类型与 [使用说明](docs/usage-data.md)

### 验证命令

```bash
RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml -p gateway-plugin-sdk --no-default-features --locked
RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml -p gateway-plugin-sdk --all-features --locked
RUST_MIN_STACK=16777216 RUSTDOCFLAGS='-D warnings' cargo +1.99.1 doc --manifest-path backend/Cargo.toml -p gateway-plugin-sdk --all-features --no-deps --locked
```

宿主集成见[系统架构](../../../../docs/architecture.md#31-插件扩展)。插件还须在目标平台验证安装、配置和实际功能
