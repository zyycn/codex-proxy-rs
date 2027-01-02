# 插件能力与回调

[返回 SDK](../README.md) · [清单与图标](manifest.md)

`contributes` 声明处理器。[完整信任](manifest.md#完整信任)下，宿主回调无需单独声明权限。宿主仍按父调用校验资源归属和使用条件

| 开发任务 | 入口 |
| --- | --- |
| 组合处理器 | [作者入口](#类型化作者入口) · [请求上下文](#请求上下文) · [能力与方法](#能力与方法) |
| 使用宿主资源 | [领域入口](#宿主资源回调) · [账号与额度](#基础事实) · [Key 预算](#client-key-预算) · [用量与计价](usage-data.md) · [模型](#key模型与模型调用) · [网络](#网络) |
| 扩展请求链 | [中间件](#洋葱中间件) · [上游适配器](upstream-adapters.md) · [组合边界](#扩展的组合边界) · [模型目录](#模型目录) · [重试](#重试决策) · [路由、调度与观察](#路由调度与观察) · [入口认证](#数据面入口认证) |
| 管理与交互 | [调用宿主管理接口](#调用宿主管理接口) · [状态、日志与迁移](#状态日志与迁移) · [管理页面](#管理页面公开入口与-cli) · [页面宿主桥](#页面宿主桥-v2) · [命令行](#命令行) |

## 类型化作者入口

启用 `io` 后，优先用 `client::PluginBuilder` 组合处理器。本文示例将入口放在 `backend/src/main.rs`，清单放在插件根目录的 `plugin.json`

```rust,ignore
use gateway_plugin_sdk::client::{PluginBuilder, methods};

let plugin = PluginBuilder::from_json(include_bytes!("../../plugin.json"))?
    .management(management_registration(), handle_management)?
    .command_line(command_registration(), handle_command)?
    .on(methods::ROUTE_MODEL, route_model)?
    .build()?;

session.run(plugin).await?;
```

`PluginBuilder::from_json` 与打包 CLI 共用[作者清单](manifest.md)，按清单响应 `plugin.register`。`build()` 核对必需处理器。模型目录、独立 Provider、上游适配器、管理和命令行注册结果各限 64 KiB，按原始 JSON 字节计

- 可直接绑定认证器、独立 Provider、受管上游、目录、管理、命令行或中间件，也可用 `on(methods::..., handler)` 注册类型化方法。方法常量固定请求、响应、阶段与载荷位置
- 状态迁移独立于能力声明。任一 `state[]` 含 `migratesFrom` 即须注册 `methods::STATE_MIGRATE`
- 分派前校验阶段并解码。`TypedCall` 含上下文、宿主客户端与取消信号。结果用 `TypedReply`，流用有界 `ResponseStream`
- 控制参数仅放普通元数据，敏感载荷会被拒绝。CLI 参数、凭据及迁移批次用二进制 JSON，管理 HTTP 正文用原始字节

## 请求上下文

入口快照在中间件改写前生成。`TypedCall` 通过 `call.context.request` 访问，`MiddlewareCall` 通过 `call.context().request` 访问。认证、中间件、路由、调度、重试、适配、观察、管理 HTTP、公开回调及内部派生调用共用。WebSocket 沿用握手快照。注册、维护、命令行等无入口时为 `None`

| `RequestContext` 字段 | 含义 |
| --- | --- |
| `method`、`uri`、`http_version` | 方法、路径及查询串、HTTP 版本 |
| `peer_addr`、`client_ip` | 直连对端 IP 与端口、宿主解析的来源 IP。可结合原始头判断代理来源 |
| `headers` | 有序，保留重复项与原始字节，可能含认证信息，勿直接记录 |

阶段改写后的头、正文与消息从对应参数或资源读取

快照、中间件、管理接口和模型观测共用 `MiddlewareHeader` 列表。Rust `value` 为 `Vec<u8>`，JSON 如 `{"name":"x-example","value":"AP8="}`。与 `MiddlewareHeaderMutation::Append.value` 同用带填充的标准 Base64，空值传 `""`，同名多值依序分传

## 能力与方法

各能力支持的版本和声明方式见[扩展项简写](manifest.md#扩展项简写)。通过 `Capability::ALL` 枚举能力，`binding_kind()` 区分随实例注册、认证映射、请求处理与事件订阅。`allowed_stages()` 给出清单可用阶段，`accepts_stages()` 检查整组声明。类型化方法的 `name()` 返回对应 RPC 名称

| 能力 | 类型化方法 |
| --- | --- |
| `middleware` | `PluginBuilder::middleware` / `middleware.handle` |
| `upstream_adapter` | `PluginBuilder::upstream_adapter` / `methods::UPSTREAM_ADAPTER_REGISTER`、`methods::UPSTREAM_ADAPTER_EXECUTE`，见[受管上游](upstream-adapters.md) |
| [`provider`](providers.md) | `provider_registration` 注册独立平台，`provider` 一并绑定标准执行，`provider_endpoints` 绑定[自定义端点](providers.md#自定义端点) |
| `model_router` | `methods::ROUTE_MODEL` |
| `model_catalog` | `PluginBuilder::model_catalog` / `methods::MODEL_CATALOG_REGISTER_V2` |
| `retry_policy` | `methods::RETRY_DECISION` |
| [`scheduler`](#账号调度) | `methods::SCHEDULE_ACCOUNT` |
| [`observer`](#请求观察) | `methods::OBSERVE` / `observer.observe`，按事件类型订阅 |
| `frontend_authentication` | `PluginBuilder::frontend_authentication` / `methods::FRONTEND_IDENTIFIER`、`methods::FRONTEND_AUTHENTICATE` |
| `management` | `PluginBuilder::management`；公开回调另用 `methods::MANAGEMENT_CALLBACK` |
| `command_line` | `PluginBuilder::command_line` |
| `maintenance` | `methods::RECONCILE`；无需功能绑定 |

## 宿主资源回调

启用 `io` 后用 `let host = &call.host;` 取得当前父调用的 `HostClient`。各领域借用同一客户端，共享身份、剩余期限、取消信号和回调预算。流句柄只在父调用内有效，按[会话生命周期](../README.md#帧与会话)回收，网络操作单独计时

| 从 `host` 选择入口 | 用途 |
| --- | --- |
| `accounts()`、`credentials()` | [账号与额度事实](#基础事实)、[主动刷新额度](#额度观测刷新)、[运行状态与凭据](#账号与凭据)、[订阅与自动重置](#公开服务) |
| `keys()`、`groups()` | [认证与授权查询](#基础事实)、[Key 目录和预算](#client-key-预算)、[自有分组和 Key](#自有资源与维护) |
| `settings()`、`usage()` | [运行设置、画像与定价](#公开服务)、[用量查询、维护与计价](usage-data.md) |
| `queues()`、`admin()` | [实时队列与内部 HTTP 分派](#调用宿主管理接口) |
| `models()`、`affinity()` | [模型目录、执行与亲和查询](#key模型与模型调用) |
| `proxies()`、`http()`、`upstream()` | [代理目录与受管 HTTP 出站](#网络)、[上游适配器的 HTTP 与 WebSocket](upstream-adapters.md#执行与受管出站) |
| `endpoints()` | [按需读取 HTTP 正文与 WebSocket 消息](providers.md#收发端点数据) |
| `state()`、`logs()`、`backups()` | [私有状态与日志](#状态日志与迁移)、[业务归档](#业务归档) |

独立平台的账号、凭据、分组和模型使用[实例资源回调](providers.md#管理账号和目录)。`provider.execute` 和 `provider.serve` 均可自行执行或使用普通宿主服务。声明 `upstream` 后，有账号的调用也可使用[托管出站](providers.md#执行请求)

同一领域可以使用不同的[宿主入口](../../../../../docs/architecture.md#宿主回调)。每个方法固定一条路径，失败后 SDK 不换路径、不自动重试

| 路径 | Rust 调用 | 回调与结果 |
| --- | --- | --- |
| 专用资源回调 | `host.accounts().facts(query)` | 直接调用 `host.data.accounts.list`，按该方法的合同收发参数与载荷，失败返回 `PluginFault` |
| [类型化公开服务](#公开服务) | `host.accounts().get_subscription(input)` | 经 `host.services.call` 调用 `accounts::GetSubscription`，输入输出由 `Operation` 决定，失败返回 `ServiceError` |
| [内部 HTTP](#调用宿主管理接口) | `host.admin().dispatch(request)` | 经 `host.http.dispatch` 进入网关路由，调用方检查 HTTP 状态并读取或关闭正文。分派失败返回 `PluginFault` |

底层 `host.call(method, params, payload)` 按 RPC 方法名发送回调。即使同属 `keys()`，`list` 也使用 JSON 控制参数和空载荷，`get_budget` 则使用空控制对象 `{}` 和承载 JSON 的二进制载荷。公开服务统一使用 `host.service::<O>(input)`，服务操作名只在服务合同内解析

### 调用宿主管理接口

服务模式下，维护任务和管理处理器用 `client::HttpRequest` 构造相对路径，调用 `call.host.admin().dispatch(request).await?`。[HTTP 入口](#http-入口)注入实例身份，写入按实例及调用作系统审计，无需管理 API Key 或 Cookie

通过 `dispatch` 访问原生接口时，账号、请求记录、统计和诊断都遵循[原生查询范围](../../../../../docs/api.md#用量查询范围)。使用[独立平台服务](providers.md#管理账号和目录)管理本实例的账号与模型，使用[用量服务](usage-data.md)查询插件业务数据

先检查 HTTP 状态，再读取或关闭正文。管理接口成功时直接返回资源，`204` 无正文。失败时按 `application/problem+json` 解析，使用 `type` 区分原因，`title` 仅供展示。字段校验错误见 `errors[].pointer` 和 `errors[].type`

独立 CLI 无网关 HTTP 路由，内部请求和队列查询返回 `fault`（`HTTP dispatcher is unavailable`）。受管出站 `host.http().send(request, body)` 不携带宿主管理身份

| 操作 | 管理接口 |
| --- | --- |
| 低频读取账号与 Key 的等待数和占用数 | [`host.queues().snapshot(query)`](#实时队列) |
| 查询管理员分组及可用成员容量 | [`GET /api/admin/account-groups`](../../../../../docs/api.md#6-账号分组)，分页读取 `items[].capacity.totalSlots`，`null` 表示不限 |
| 调整启用状态、权重、并发上限或分组 | [`POST /api/admin/accounts/batch-update`](../../../../../docs/api.md#5-账号)，单个账号也可用，只提交需要修改的字段 |
| 修改账号名称 | [`POST /api/admin/accounts/update`](../../../../../docs/api.md#5-账号)，先读取账号详情，保留其余必填设置 |

单改权重用 `POST` 向 `/api/admin/accounts/batch-update` 发送 `{"accountIds":["acct_example"],"weight":7}`，带 `Content-Type: application/json`

`concurrencyLimit: null` 恢复继承，`groupIds` 整组替换。[账号写入](../../../../../docs/api.md#管理写入一致性)不比较版本，仅增删自有组成员用[自有资源回调](#自有资源与维护)

#### 实时队列

在管理或维护处理器中按 ID 批量读取。账号和 Key 合计 1～200 个 ID，越界返回 `invalid_input`。两组结果各自保持输入顺序，未查询的一组为空

SDK 以插件身份调用 [`POST /api/admin/queues`](../../../../../docs/api.md#实时队列)，可获取所查账号和 Key 的完整计数。管理员身份只能读取内置账号的计数。一个请求可以持有 Key 租约并在账号队列等待，跨层相加会重复计数

```rust,no_run
use gateway_plugin_sdk::{PluginFault, client::HostClient};
use gateway_plugin_sdk::call::queues::{QueueQuery, QueueSnapshot};

async fn queues(host: &HostClient) -> Result<QueueSnapshot, PluginFault> {
    host.queues().snapshot(QueueQuery {
        account_ids: vec!["acct_example".into()],
        client_key_ids: vec!["key_example".into()],
    }).await
}
```

- **计数**　读取 `accounts[].ordinary`、`accounts[].reserved` 和 `client_keys[].counts` 的 `waiting` 与 `in_flight`。计数不可读为 `None`，没有队位或租约为 `Some(0)`。查询不验证资源存在性，不预留容量。调度处理器直接使用[本轮候选](#账号调度)
- **响应**　SDK 通过内部 HTTP 分派一次。HTTP 200 的正文直接解析为 `QueueSnapshot`，并校验两组 ID 的顺序和数量。正文上限 256 KiB，超限返回 `capacity`，读取失败或超限时尝试关闭
- **失败**　HTTP 4xx 或 5xx 且 Problem 有效时，返回 `code` 为 `rejected` 的 `PluginFault`。`http_status` 保留 HTTP 状态，`message` 取自 `title`，`details` 保留完整 Problem。状态与正文不符、响应格式错误或 ID 顺序不符时返回 `fault`

### 基础事实

基础事实接口提供账号分页、Key 分组绑定及额度观测。查询不进入模型执行链，也不触发计费；账号凭据使用[账号接口](#账号与凭据)读取

| SDK 方法 | 回调 | 查询与结果 |
| --- | --- | --- |
| `host.accounts().facts(query)` | `host.data.accounts.list` | `AccountFactsQuery` 可选 `provider_id`、`cursor`，必填 `limit`（1～200）。按账号 ID 升序，`next_cursor=null` 表示末页 |
| `host.accounts().quota(query)` | `host.data.quota.get` | 用 `QuotaFactsQuery { account_id }` 读取 Provider 现有观测，不访问上游刷新 |
| `host.accounts().quota_details(query)` | `host.data.quota.details` | 用 `QuotaFactsQuery { account_id }` 读取完整额度事实，包含窗口归属、触顶和点数 |
| `host.accounts().quota_history(query)` | `host.data.quota.history` | 按账号、窗口键和时间范围分页读取已保留的额度观测 |
| `host.keys().facts(query)` | `host.data.keys.get` | 用 `ClientKeyFactsQuery { client_key_id }` 读取当前 Key 的启用状态及显式分组 ID，不返回密钥 |
| `host.keys().check_access(query)` | `host.data.access.check` | 用 `AccessQuery { client_key_id, account_ids, upstream_model }` 读取 Key 对指定账号及可选上游模型的冻结授权 |
| `host.keys().verify_client(request)` | `host.client.verify` | 用 `VerifyClientRequest { authorization }` 复用入口认证，返回 `VerifiedClient { client_key_id }` |

类型在 `call::data`。控制参数为 `{}`，查询和结果使用二进制 JSON；事实结果固定 `schema_version=1`，认证结果只包含 `client_key_id`。
SDK 解析响应时忽略未知字段，包含账号分页、账号及额度窗口；已知字段按声明校验类型与必填性，账号、Key 与额度查询拒绝未知字段，认证与权限查询忽略未知字段。
插件须通过 `engines.codex-proxy-rs` 限定支持所用接口和字段的宿主版本

`host.keys().facts` 每次读取当前管理数据，返回 `client_key_id`、`enabled`、`group_ids`；不存在的 Key 沿用事实接口的 `rejected` 错误

`group_ids` 表示显式绑定，包含停用分组，不是最终可路由账号集合；空绑定也不代表单账号范围。通过 `host.accounts().facts` 关联账号时需完整遍历分页，结果包含停用账号。跨查询关联及同步策略由插件负责，这些调用不构成跨查询事务，管理员修改绑定后应重新检查。
账号仅返回 `account_id`、`provider_id`、`name`、`email`、`group_ids`、`enabled` 和 `updated_at_ms`，不附带令牌或代理信息。
`name` 和 `email` 来自宿主已保存的账号资料；没有邮箱时 `email=null`，读取不会请求上游个人信息。
`host.accounts().quota` 仅返回观测时间与窗口的 `key`、`window_seconds`、`used_percent`、`reset_at_ms`。
时间均为 UTC Unix 毫秒，比例为百分数；未知值保留 `null`，不能解释为 0。`observed_at_ms=null` 表示没有可用观测时间，
不保证当前缓存新鲜，不提供历史快照或多个查询之间的原子一致性

`host.accounts().quota_details` 保留 Provider 已解释的 `limit_reached`、窗口 `group`、`label`、`limit_id`、`limit_name`、`role`
及点数 `has_credits`、`unlimited`、`balance`；缺失值仍为 `null`，不返回上游原始文档，不发起刷新

`host.accounts().quota_history(QuotaHistoryQuery { account_id, window_key, start_ms, end_ms, cursor })` 按请求完成时间倒序返回
`[start_ms, end_ms)` 内的同桶读数。窗口键与 `host.accounts().quota_details` 相同，区间最长 366 天。每个样本包含
`observed_at_ms`、`used_percent` 和当时观测到的 `reset_at_ms`、`plan_type`，后两项可为 `null`。
首次省略游标；即使 `samples` 为空，只要有 `next_cursor` 就沿用原查询继续。末页的 `baseline` 是起点前最近的同桶读数，
最多向前查一个等长区间。例如查最近 48 小时，基线最多再向前找 48 小时；没有基线时返回 `null`

历史来自保留的已结束请求，不含独立额度刷新。Provider 未提供可解析的同桶观测时没有样本。
缺样不代表零；跨重置或套餐变更不能直接相减。这是观测记录，不是精确消耗账本。
分页不冻结数据，长区间建议在后台读取并复用结果

`host.keys().verify_client` 使用当前请求设置和原认证计划，包含外部 principal 到 Key 的映射；没有 HTTP 入口时使用当前发布配置。
认证可以调用认证插件，继续扣减父预算并响应取消；验证成功不做推理准入、账号租约、使用记录或计费。
授权原文只作本次认证输入，不进入返回值

`host.keys().check_access` 与 `host.models().list`、显式 Key 模型执行共用父调用内的身份和冻结权限快照。
账号或模型不在冻结范围内时返回 `allowed=false`，不存在或不可用的 Key 沿用 Core 的身份拒绝。
它们不建立模型执行图，不受模型递归深度或当前实例已入链影响；健康、冷却、额度、租约与实时可用性由实际执行检查。
`upstream_model` 使用上游模型名，省略时只判断账号范围；返回结果不承诺后续请求一定可以执行

```rust,ignore
use gateway_plugin_sdk::call::data::{AccountFactsQuery, QuotaFactsQuery};
let page = call.host.accounts().facts(AccountFactsQuery {
    provider_id: Some("openai".into()), cursor: None, limit: 100,
}).await?;
for account in page.accounts {
    let quota = call.host.accounts().quota(QuotaFactsQuery { account_id: account.account_id }).await?;
    // 插件自行解释样本的新鲜度并计算展示或预测结果。
}
```

`observer` 的 `request_completed` 事件提供请求最终用量、时间和结算事实；该投递有界、不是历史补偿接口。
本接口不提供 SQL、池汇总、健康分、额度预测或历史使用记录查询；插件可通过 `host.state()` 保存自身结果

### 额度观测刷新

| SDK | 回调 | 行为 |
| --- | --- | --- |
| `host.accounts().quota(query)` | `host.data.quota.get` | 仅读快照，不访问上游 |
| `host.accounts().refresh_quota(query)` | `host.quota_observations.refresh` | 按 Provider 凭据、代理、超时及存储规则刷新，可能更新账号可用性 |

两者用 `call::data::QuotaFactsQuery` 和 `QuotaFacts`。控制参数 `{}`，输入输出用二进制 JSON

- 刷新不消费重置券、不重置 Key，亦不保证新周期、新样本或发生重置
- 账号不存在返回 `rejected`。不支持刷新（如 OpenAI URL + Key）返回 `invalid_input`。其他失败沿用管理错误映射
- 遵守父调用期限和取消。结果未知仍可能已落库。SDK 不自动重试，插件负责限频。失败、空值或旧快照均不能证明恢复

### 账号与凭据

运行状态与原始凭据分开读取，类型见 `call::host`

| SDK 方法 | 回调 | 行为 |
| --- | --- | --- |
| `host.accounts().list(query)` | `host.auth.list` | 分页查询内置账号，可按 `provider_id` 过滤，返回不含原始凭据的运行投影 |
| `host.accounts().get_runtime(query)` | `host.auth.get_runtime` | 读取单个账号的运行状态与凭据版本 |
| `host.credentials().get(query)` | `host.auth.get` | 原始凭据只放在二进制载荷中 |
| `host.credentials().save(request)` | `host.auth.save` | 新建时显式提供 Provider，由宿主生成账号 ID。替换时必须提交精确 credential revision |

内置账号无需安装允许列表。宿主校验归属、资格、凭据版本及并发事务。独立平台通过[自有账号入口](providers.md#管理账号和目录)管理。日志、审计正文和控制元数据禁含原始凭据

### 自有资源与维护

声明 `maintenance` 并注册 `methods::RECONCILE`，宿主会在实例启用发布、进程恢复及配置变更后调用
`plugin.reconcile`，每轮完成后等待 30 秒补偿。处理器必须幂等；调用可能重复，配置通知会合并，不表示逐条账号事件。
每个实例串行执行，不同实例相互独立；处理预算按[会话声明](../README.md#声明调用预算)生效，返回值不消费，调用失败后等待 5 秒重试。维护失败不回滚已经提交的资源，
下一次对账继续补齐。只读校验、准备候选与 CLI 帮助不会启动维护；停用、替换和宿主关闭时取消旧任务

维护与其他处理器共用以下资源方法：

| SDK 方法 | 参数与行为 |
| --- | --- |
| `host.groups().ensure(GroupEnsureRequest)` | `resource_key`、`name`、`color`、可选 `description`；首次创建，之后返回已有 `{id,name,enabled}` |
| `host.groups().change_members(GroupMembersChange)` | `resource_key`、`add`、`remove`；两列表合计最多 200 个账号 ID，不得重复或交叉，返回实际 `added`／`removed` 数量 |
| `host.keys().ensure(KeyEnsureRequest)` | `resource_key`、`name`、非空 `group_resource_keys`（最多 64 个）、`max_concurrency`、`requests_per_minute`、`daily_limit_usd`、`weekly_limit_usd`；返回 `{id,name,enabled}`，预算零值沿用原生无限制语义 |

资源键使用 1～64 位小写字母、数字、`_`、`.`、`-`，首位为字母或数字，在实例和资源类型内唯一。
归属由宿主签发，插件不能指定其他实例。`ensure` 只在首次创建时使用属性，不覆盖管理员对名称、启用状态或限制的修改；
同名的管理员资源不会被接管，名称冲突会失败。账号已被删除时增量加入会忽略该 ID。
无实际变化时不会写审计或递增配置版本。创建与归属登记、成员变更、实例版本复验均在同一事务完成

升级沿用实例资源，停用保留分组与 Key 的归属和启用状态。只要保留归属，管理员就不能删除这些资源。删除实例会解除归属，已有分组和 Key 保留。新安装的实例不会接管它们

解除归属后，分组仍须先移出插件账号并解除 Key 引用，Key 须等[任务绑定](providers.md#任务账号绑定)到期或释放后才能删除。普通请求范围与入口认证中的 ID 引用不登记资源归属。
Key 明文仍通过宿主管理面查看，插件模型调用使用返回的 Key ID

典型处理器先确保分组存在，再通过 `host.accounts().facts` 分页查询账号并增量补齐成员，最后确保 Key 存在。
插件可将当前及未来新增账号纳入分组，筛选和同步策略由插件决定

### 业务归档

启用 `io`，用 `call.host.backups().create().await?` 生成可恢复的 `.sql.gz`，沿用[内置备份规则](../../../../../deploy/README.md#备份内容与限制)，无需 S3/R2。归档含凭据与私有状态，须限制访问并保护传输和存储

```rust,ignore
let mut archive = call.host.backups().create().await?;
let metadata = archive.metadata().clone();
while let Some(chunk) = archive.read().await? {
    upload.write_chunk(chunk).await?;
}
upload.finish(metadata.size_bytes, &metadata.sha256).await?;
```

`upload`、调度、存储、校验、重试与保留归插件。每次创建均为新快照，多目标须同源时一次分发或暂存

| 操作 | RPC 合同 |
| --- | --- |
| `host.backups().create()` | `host.backup.create` 接收空对象。压缩和审计成功后返回 `BackupMetadata { backup_id, file_name, size_bytes, sha256 }`。大小与十六进制 SHA-256 均对应压缩字节。对象键可用完整 `backup_id`，下载建议名 `file_name` 可能重复 |
| `archive.read()` | `host.backup.stream_read` 接收 `StreamRead { stream: backup_id, maximum_bytes }`。单次最多读取 256 KiB，`maximum_bytes` 必须为正数。结果为空对象，分块放在二进制载荷中。累计读满 `size_bytes` 后 SDK 返回 `None`，提前截断返回错误 |
| `archive.close()` | `host.backup.stream_close` 接收 `StreamClose { stream: backup_id }`，返回空对象。提前停止读取时主动关闭，SDK 在读完或关闭后再次关闭无操作 |

- 每个 Runtime 仅允许一份插件归档在生成或读取，占用返回 `capacity`。统计重建中须等就绪
- 取消 `read()` 等待后可续读。读完、关闭、父调用结束或取消即释放，不能跨调用
- 生成与读取消耗[父调用预算](../README.md#声明调用预算)。维护默认 120 秒，按归档与上传耗时调整。宿主记 `backup.archive_exported`，内置列表不跟踪插件上传

### Client Key 预算

预算接口可查询和修改全部 Client Key 的日／周金额上限、用量与窗口，包括管理员和其他插件创建的 Key

类型位于 `call::key_budgets`；下列预算方法控制参数为 `{}`，输入输出为二进制 JSON：

| SDK 方法 / 回调 | 输入与结果 |
| --- | --- |
| `host.keys().get_budget` / `host.keys.get_budget` | `{client_key_id}`；返回 `KeyBudget`，包含 ID、日／周上限及已用金额、日／周重置时间 |
| `host.keys().update_budget_limits` / `host.keys.update_budget_limits` | `{client_key_id, daily_limit_usd?, weekly_limit_usd?}`；至少指定一项；返回 `{client_key_id}` |
| `host.keys().reset_budget` / `host.keys.reset_budget` | `{client_key_id, period}`；`period` 必填，取 `daily`、`weekly` 或 `all`；返回 `{client_key_id}` |
| `host.keys().get_budget_window` / `host.keys.get_budget_window` | `{client_key_id, period}`；`period` 为 `daily` 或 `weekly`；返回 `{revision, explicit, starts_at_us, ends_at_us, used_usd}` |
| `host.keys().set_budget_window` / `host.keys.set_budget_window` | `{client_key_id, period, expected_revision, window}`；返回 `{revision}` |

`host.keys().list` / `host.keys.list` 使用目录的控制参数编码，仅返回 `{id,name,enabled}` 和游标。
上述操作均接受 Key ID，不接受 Key 明文，也不要求先查询目录

金额为非负十进制字符串，沿用原生金额精度；上限 `"0"` 表示不限。`KeyBudget` 的字段为
`daily_limit_usd`、`weekly_limit_usd`、`daily_used_usd`、`weekly_used_usd`、`daily_resets_at_ms`、`weekly_resets_at_ms`；
时间为 UTC Unix 毫秒，原生窗口尚未开启或已过期时返回 `null`；显式窗口到期后仍保留金额与结束时间。
读取不触发准入、开启窗口或清零，停用的 Key 仍可管理

上限更新仅写入提供的日／周金额；省略或 `null` 的项保持不变。它保留已用金额、窗口到期时间、费用历史及其他 Key 配置。
写入复用 Key 行锁，与结算串行；实际变化时实例版本复验、修改、配置 revision 和审计在同一事务提交，并通知原生配置发布。
相同值再次赋值不产生新 revision 或审计；并发更新按事务顺序生效，同一字段由后提交的值覆盖，接口不提供调用去重或比较交换。
将非零上限降低到已用金额及以下会拒绝后续准入，提高限额可恢复准入，在途请求仍按原生规则完成和结算

重置清零所选周期、退出显式模式并清除到期时间，保留额度上限、密钥和历史费用事件；所选窗口下次使用时按原生规则重新开启。
费用按完成时间归属，重置前完成但延迟落盘的费用不会重新扣入已重置周期，重置后完成的在途请求仍正常扣额。
实例版本复验、清零和审计在同一事务提交，推进窗口 revision，不推进配置 revision。每次调用均执行新重置，可能清掉两次调用之间的新消费

SDK 不自动重试。超时或断连不能证明写入未提交；重试上限赋值也可能覆盖期间其他调用的修改。
不存在的 Key 返回 `rejected`；写入事务复验发现实例停用或版本变化时返回 `conflict`，
非法输入返回 `invalid_input`。账号关联、预算分配和重置触发由插件决定，宿主不自动串联上述接口

显式窗口的 `window` 为 `{starts_at_us, ends_at_us}`，两端均为 UTC Unix 微秒，采用左闭右开区间，起点须早于终点。
接管已有窗口时，直接回传 `host.keys().get_budget_window` 返回的微秒值；截断到毫秒可能改变窗口边界。
设置窗口保留金额上限，并从原生费用事件计入区间内已完成请求；待落盘费用由现有准入和结算路径处理。
窗口未开始或已到期时拒绝新请求，错误码为 `key_budget_window_inactive`，即使金额上限为零也不放行；
宿主不按日历推进显式窗口。结算按完成时间归属，迟到费用不会计入其他周期。
`window` 必填；传 `null` 退出显式模式并保留当前边界与消费。起点之前仍拒绝准入，到期后按原生规则继续

业务备份不包含逐请求费用。若新边界需要缺失的费用历史，设置返回 `conflict`，原窗口不变。
相同边界可以沿用已用金额；起点不早于完整费用历史的窗口可正常设置。新周期到来前无需清零

`expected_revision` 来自窗口查询，作为该 Key 的操作标识。日／周控制操作共用窗口 revision，
设置窗口或手动重置时递增，消费和日历滚动不推进。操作参数、窗口与审计在同一事务提交：

- 最近一次提交以相同版本、调用来源与参数重试，返回已提交的 revision，不重复改金额或写审计
- 同一版本换参数、较旧版本或尚不存在的版本均返回 `conflict`
- 只保存最近操作的参数，不保存历史回包；新操作先读取当前窗口版本

账号关联、观测新鲜度与周期判断由插件负责，宿主不推断账号周期，也不维护插件同步进度。
插件在私有状态中保存完整待提交操作，再调用窗口接口；结果未知时保留原参数重试，收到冲突后由插件决定如何处理。
私有状态与预算修改不是同一事务。停用插件不会撤销已设窗口，窗口到期后仍拒绝准入；
可显式释放控制，或通过原生手动重置恢复日历规则

### Key、模型与模型调用

| SDK 方法 | 回调 | 行为 |
| --- | --- | --- |
| `host.keys().list(query)` | `host.keys.list` | 分页返回 `{id, name, enabled}` |
| `host.models().list(query)` | `host.models.list` | 以显式 `client_key_id`、`protocol` 和 `client_version` 查询模型 ID。协议值 `codex` 查询 Responses 执行协议（`openai`）下该 Key 可见的目录 |
| `host.models().execute(request, body)` | `host.model.execute` | 等待执行结束，返回执行结果和 `ModelEventBatch` |
| `host.models().execute_stream(request, body)` | `host.model.execute_stream` | 返回单消费者 `ModelStream`。用 `request_id()` 取得子请求 ID |
| `stream.read(maximum_bytes)`、`stream.close()` | `host.model.stream_read/close` | 按批读取，结束返回 `None`。取消一次等待后续读沿用原预算，提前结束时主动关闭 |

两种模型执行均经过 Core 的路由、准入、租约、重试、账本和计费链路

模型请求正文使用独立的二进制载荷，不共用响应缓冲预算。宿主从有效设置
`responses_max_decompressed_body_bytes` 取得原始正文预算 `L`，通过
`call::model::request_payload_limit(L)` 为内部请求预留 JSON 字符串转义和元数据空间
（`2 × L + 64 KiB`，受请求编码的 32 位分段长度约束）。超限返回带 HTTP 413 的
`invalid_input`，不启动模型执行。上游适配器的请求 `GPAQ` 也使用请求预算。

`host.model.execute` 的非流式响应按 `RpcLimits.maximum_buffered_body_bytes` 收集，默认 1 MiB。
`host.model.stream_read` 的 `maximum_bytes` 指定完整编码批次的预算，范围为 1 字节至 8 MiB，包含批次和事件的编码开销。
当预算放不下当前事件时，宿主返回 `capacity` 并保留该事件，插件可以增大预算重读。RPC 分片大小和信用窗口不限制事件总长

HTTP 和 request 中间件使用有效请求设置。attempt、outbound、路由、调度、重试及上游适配器沿用冻结的模型请求预算。
显式 Key 的预检与执行共用父调用内的身份快照，后续发布的配置在新的父调用解析身份时生效

`ModelExecuteRequest.client_key_id` 可显式选择执行 Key，不与触发插件的父请求 Key 求交。省略时继承现有模型父请求身份；没有模型父请求的调用必须提供 Key。所选 Key 的启用状态、模型规则、账号组、并发和预算继续由 Core 执行
嵌套调用与显式 Key 调用继承入口快照中的客户端 IP 和 User-Agent；没有 HTTP 入口的后台调用保持来源未知

模型事件使用 `call::model::ExecutionEvent` 的 `GPE2` 封套，将 canonical 事实、宿主事实和原始 wire 分段编码。`host` 包含费用及定价明细、完整上游观测、会话状态和改写来源；当前 wire 与原始 wire 都保留二进制字节；`WirePayload::WebSocket` 独立保留完整文本消息和可选 JSON 视图，不把未知文本改造成 SSE。读取或回传快照不触发第二次计费、续接提交或发送状态更新。
非流式模型结果通过 `ModelEventBatch` 的 `HME1` 有界二进制批次返回；流式句柄只在创建它的父调用内有效。
发起回调的插件实例在子调用中跳过，Core 在单次执行的子调用图内限制递归深度、总数和并发，避免插件调用自身形成环。
每次模型执行独立计时并建立调用图。父调用结束会取消未完成的执行，连接空闲不消耗后续执行的期限

`host.affinity().lookup(request)` 经 `host.affinity.lookup` 查询 Provider 已持久化的真实亲和键。命中只是账号偏好，
后续执行仍重新检查当前 Key 规则、账号资格和租约

### 网络

`host.http().send(request, body)` 接收 `call::host::HttpRequest`，返回响应头与 `HostHttpBody`。正文用 `read()` 按需读取，
用 `collect(maximum_bytes)` 有界收集，提前结束用 `close()`；EOF 与重复关闭不再调用宿主。
父调用取消或结束时宿主回收未关闭的流，SDK 不后台预读。取消一次 `read()` 等待后，再次读取会继续同一次操作，不丢弃已经返回的分块。
账号上游使用同一正文对象，使用方式见[受管上游](upstream-adapters.md)

`host.http().account(AccountHttpRequest { account_id, credential_revision, request }, body)` 经 `host.http.account` 使用账号代理并返回 `HostHttpBody`。每次发送要求账号存在、已启用且凭据版本匹配。版本变化时须重新读取凭据。
插件提供请求头与正文，宿主不注入账号认证或申请推理租约。无显式代理时使用部署默认出口，代理不可用时直接失败

`host.http().proxy(ProxyHttpRequest { proxy_id, request }, body)` 经 `host.http.proxy` 使用指定代理，无需绑定账号，返回响应头与 `HostHttpBody`。
宿主每次发送读取代理配置，已发出的请求沿该出口完成。代理不存在、禁用或连接失败时直接报错，历史测试结果不限制发送。插件提供目标请求头与正文，宿主仅处理代理认证

`host.proxies().list(ProxyListRequest { page, page_size, search })` 经 `host.proxies.list` 查询代理目录。
`page` 从 1 开始，`page_size` 为 1–200，`search` 可省略，默认空字符串，最多 256 字节且不能包含控制字符。
返回 `{ items: [{ id, name, enabled }], total, page, page_size }`，包含禁用代理，不返回连接地址、凭据或账号信息。
查询和结果使用二进制 JSON 载荷，控制参数及结果均为 `{}`；目录展示不代替发送时的状态校验

受管 HTTP 的请求和响应 `headers` 以及响应 `trailers` 使用有序的 `(String, Vec<u8>)` 二元组列表，保留重复头与非 UTF-8 值。
JSON 中每项形如 `["x-example","AP8="]`，第二项是标准带填充的 Base64 字符串。响应另有 `http_version`。
读取至 EOF 后通过 `body.trailers()` 取得完整尾部头，读取中只包含已收到的部分。
`collect` 只返回正文，需要尾部头时使用 `read`；底层非流式回复携带 `trailers`，流式回复在 `stream_read` 中交付尾部头

`host.http.do/do_stream` 及流读取、关闭方法共用受管 HTTP。正文走独立二进制载荷。Host 管代理、超时、背压与 DNS，保留目标 Host 和 TLS 域名校验，不按插件身份限地址段，不自动跟随重定向

- **期限**　等响应头、上游 WebSocket 握手、单次收发各限 120 秒，剩余调用期限更短则从短。已建流及连接逐次计时，仍受父资源取消约束
- **大小**　含 `host.http.account`、`host.http.proxy` 及 `host.upstream.http.do[_stream]`。实际出站正文受 `responses_max_decompressed_body_bytes` 限制，不加模型请求转义余量，不扩大响应缓冲及流窗口
- **拒绝**　超限返回 HTTP 413、`invalid_input` 及 `not_sent`，不发送。无有效配置时拒绝非空正文，空正文不占预算

| 阶段 | 预算来源 |
| --- | --- |
| HTTP / request | 有效请求设置 |
| attempt、outbound、路由、调度、重试、适配器 | 执行冻结值 |
| 注册 | 编译中配置，首次发布前允许非空正文 |
| 其他 | 当前发布配置 |

期限耗尽返回 `timeout`，解析、连接或响应读取失败返回 `upstream`。错误 `details.kind` 和 `details.reason` 保留 Host 的故障分类与原因标记，响应正文仍由插件读取；协议故障不应直接展示内部消息

## 请求扩展

### 洋葱中间件

所有挂载固定使用 `reject`。正常短路可直接返回有效结果，需要继续时由插件显式调用一次 `next`。处理器退出、超时或回包无效时，宿主不补调下游。下游已失败且插件调用也失败时保留原始下游错误

`middleware.version: 7` 统一用 `ctx + next`。清单选边界，绑定定顺序，不按路径、消息或步骤增设处理器。单边界直接声明调用类型，跨边界用 `MiddlewareCall` 匹配类型化视图，其余交给 `call.forward().await`

| 挂载 | SDK 视图 | 默认终端 |
| --- | --- | --- |
| [`http`](#http-入口) | `HttpCall` | 路由匹配、认证、正文解析与既有 HTTP handler |
| [`websocket`](#下游-websocket-消息) | `WebSocketCall` | 入站业务消息分派／出站连接写入 |
| [`service`](#公开服务) | `ServiceCall` / `TypedServiceCall<O>` | 已登记的公开业务服务 |
| [`request`](#模型请求与-attempt) | `RequestCall` | 一次逻辑模型请求 |
| [`attempt`](#模型请求与-attempt) | `RequestCall` | 本次已选 Provider 和账号的执行 |
| [`outbound`](#上游出站准备) | `OutboundCall` | 原样返回准备结果，不发送网络 |

`PluginBuilder::middleware` 与 `MiddlewarePlugin::new` 共用 `MiddlewareInput` / `MiddlewareOutput`

- **调用**　`next.run(input)` 消费自身，至多一次，结果逆序返回。重试与独立子请求走宿主执行服务
- **预算**　往返处理共用 `timeout_ms`。挂起释放执行名额，获准后继续。仅等待 `next` 时暂停计时，同时等待普通回调则继续计时。见[并发与期限](../README.md#并发与期限)
- **回收**　请求期限、下游超时与取消独立。客户端取消或插件退出即结束等待并回收
- **分派**　`host.admin().dispatch` 复用 [HTTP 入口](#http-入口)及原生路由。非 HTTP 类型化主动调用走 [`service`](#公开服务)

#### 公开服务

服务合同位于 `call::services`，`Operation` 关联稳定名称、输入和输出类型。领域方法复用 `host.service::<O>(input)`，错误类型为 `ServiceError`。例如 `host.settings().load()` 对应 `host.service::<settings::Load>(())`

服务中间件用 `ServiceCall::is::<O>()` 匹配操作，
`into_typed::<O>()` 取得可修改输入、单次 `next`、父调用标识及宿主客户端。
返回 `ServiceResponse::from_result::<O>(result)` 可以改写结果、短路或恢复业务错误；
不感兴趣的操作调用 `forward()`。公开值完整传递，类型校验不承担字段权限控制

| `host.settings()` 方法 | `settings` 操作 |
| --- | --- |
| `load`、`replace` | `Load`、`Replace` |
| `preview_prompt_rewrite`、`preview_privacy_policy` | `PreviewPromptRewrite`、`PreviewPrivacyPolicy` |
| `api_key_exists`、`regenerate_api_key`、`delete_api_key` | `ApiKeyExists`、`RegenerateApiKey`、`DeleteApiKey` |
| `pricing`、`preview_pricing_sync`、`sync_pricing`、`update_pricing` | `Pricing`、`PreviewPricingSync`、`Sync`、`Update` |
| `client_profile_options`、`preview_client_profile` | `ClientProfileOptions`、`PreviewClientProfile` |

插件回调和 CLI 经注册表主动调用时统一进入一次 `service` 组合；网关原生设置接口由 HTTP 总入口包裹。
各入口共用同一业务实现，业务方法内部调用不重复进入 `service` 组合。
其他管理接口复用既有 HTTP 路由，不要求按内部方法另建服务目录；既有账号、Key 等资源回调不自动进入 `service` 组合

`Load`（`settings.load`）读取持久化的运行设置和 `config_revision`。`request_profiles` 只含已保存的画像，读取不会初始化缺失项。查询某个 Provider 的有效全局画像，使用 `ClientProfileOptions` 返回的 `globalConfiguration`。当前请求经中间件、Client Key 改写后的值见[模型请求与 attempt](#模型请求与-attempt)

`host.settings().load()` 读取完整 `model_mappings`，包含原生设置中隐藏的独立平台限定名及直接或间接指向它的别名。`replace` 整体替换映射。为本实例配置 `team-chat → p-team/chat` 时，先读取所有映射，保留其他平台的条目，修改后用相同版本提交。映射上限与原生接口的保护规则见[模型映射](../../../../../docs/api.md#模型映射)

`host.settings().pricing()` 可读完整价目配置，包括已保存的独立平台覆盖项。`update_pricing` 要求平台在 `supported_bands` 中声明可用档位。独立平台通过[端点或模型声明价目](providers.md#计价)

写入时从读取结果构造完整命令，保留 `config_revision` 作为 `expected_revision`。例如调整默认账号 RPM

```rust,no_run
use gateway_plugin_sdk::client::HostClient;
use gateway_plugin_sdk::call::services::{
    ServiceError, settings::{MutationContext, ReplaceRuntimeSettings, RuntimeSettings},
};

async fn set_rpm(
    host: &HostClient,
    context: MutationContext,
    rpm: u32,
) -> Result<RuntimeSettings, ServiceError> {
    let mut command = ReplaceRuntimeSettings::from(host.settings().load().await?);
    command.max_rpm_per_account = rpm;
    host.settings().replace((context, command)).await
}
```

版本过期返回 `conflict`，重新读取并核对变更后再提交。`provider_settings` 只替换提交的 Provider 对象，由所属 Provider 校验。画像更新在 `request_profile_updates` 中按 Provider 指定，省略保留，显式 `null` 删除已保存值

命令须保留全部必填设置

- [默认账号 RPM](../../../../../docs/api.md#并发与排队) `max_rpm_per_account`、[过载处理](../../../../../docs/api.md#容量拒绝与重试) `overload_wait_action`（`return_error`、`switch_account`、`retry_same_account`）、`overload_retry_delays_seconds`
- `openai_request_settings`、`openai_websocket_pool`、`require_codex_client`、`reset_credit_on_low_weekly_quota`、`reset_credit_also_on_expiry`
- [提示词改写](../../../../../docs/api.md#提示词改写) `prompt_rewrite_rules`（空数组清空）、[账号保护](../../../../../docs/api.md#账号错误保护) `account_error_protection`、[会话保护](../../../../../docs/api.md#会话错误保护) `session_error_protection`

`Replace` 先提交设置与审计，再发布。中间件改写返回值仅影响调用结果，不持久化、不回滚

`openai_request_settings.correlation_scope` 控制[关联标识与缓存键的隔离范围](../../../../../docs/api.md#关联标识隔离范围)。默认值 `OpenAiCorrelationScope::ClientAccount` 按账号隔离，`OpenAiCorrelationScope::ClientKey` 允许同一 Client Key 跨账号沿用。

`host.accounts().get_subscription((account_id, expected_proxy_id))` 调用 `accounts::GetSubscription`，只查询订阅，返回 `Option<ProviderSubscription>`。
传入 `Some(proxy_id)` 要求账号仍绑定该可用代理，不能改选出口。发送前发现绑定不符、身份变化或凭据版本冲突时返回 `conflict`

- 标准字段含义见[订阅信息](../../../../../docs/api.md#订阅信息)。SDK 字段使用 snake_case，时间为 RFC 3339，不含展示文本
- `upstream` 是同一次查询返回的完整 JSON 对象，类型为 `serde_json::Map<String, serde_json::Value>`。保留上游字段名、值和嵌套结构，不保证原始字节或键顺序。即使无法识别套餐和周期，插件也可从中读取新字段。对象可能包含账号和订阅标识，避免直接记录或展示全文
- 上游查询失败、响应不是有效对象、账号标识不符或发出请求后身份或凭据版本变化时返回 `None`，不能据此推断付款状态

`accounts::GetResetCreditAutomation` 按账号 ID 查 `ResetCreditAutomationStatus`。`accounts::SetResetCreditAutomation` 接收 `(account_id, enabled)`，返回保存后状态。宿主提供审计主体与调用标识。两者沿用原生校验及自动重置逻辑，不即时查卡或消费

- 状态含开关、全局提前分钟数、临期并行触发 `also_on_expiry`、生效周额度阈值（临期模式 `None`）、下次发现及使用时间、最近结果。时间为 RFC 3339，无计划为 `None`
- [重置条件](../../../../../docs/api.md#主动额度重置卡)用 `settings::Load` / `Replace` 读写 `reset_credit_on_low_weekly_quota`、`reset_credit_also_on_expiry`、`reset_credit_lead_minutes` 和可选 `reset_credit_max_weekly_remaining_percent`

```rust,ignore
let accounts = host.accounts();
let before = accounts.get_reset_credit_automation(account_id.clone()).await?;
let after = accounts.set_reset_credit_automation((account_id, true)).await?;
```

服务错误保留分类与完整业务文案，子调用继承冻结发布计划及取消信号。
插件显式再次调用服务时继承发起实例链并跳过相同实例，防止无限递归；无 service 绑定时直接分派业务实现，仍保留空计划快照、父子关联和取消信号。
原生业务方法保留类型化调用，不为服务组合增加 JSON 编解码

#### HTTP 入口

省略 [`contributes.middleware.httpPaths`](manifest.md#扩展项简写) 时，HTTP 挂载接收所有请求。声明后，宿主只调用命中任一规则的插件。宿主用 [wildmatch](https://docs.rs/wildmatch/2.7.0/wildmatch/) 匹配整个原始路径，区分大小写，不解码百分号转义，也不比较查询参数。规则中的 `*` 匹配任意数量的字符，包括 `/` 和空串，`?` 匹配一个字符。其他字符按字面匹配

| 规则 | 命中示例 | 跳过示例 |
| --- | --- | --- |
| `/v1/compress` | `/v1/compress?debug=1` | `/v1/compress/`、`/v1/compression` |
| `/v1/compress/*` | `/v1/compress/`、`/v1/compress/chat/completions` | `/v1/compress`、`/v1/models` |
| `/aaa/*/bbb` | `/aaa/x/y/bbb`、`/aaa//bbb` | `/aaa/x/bbb/extra` |
| `/v?/models` | `/v1/models` | `/v10/models` |

宿主在每次进入 HTTP 链时选定插件。未命中的请求跳过该插件的 RPC 和故障策略。插件可改写路径、正文后调用 `next`，继续执行已选中的后续中间件和宿主路由，目标接口照常鉴权。链内改写不会重新选择插件，`host.admin().dispatch` 发起的子请求按自己的路径选择。该字段只限定 `http` 挂载，其他阶段各自匹配

`HttpCall.request` 提供 method、URI（含 query）、HTTP version、完整多值 headers、`settings`、`timeout_ms` 和 `HttpBody`。
调用发生在路由匹配之前，管理接口、模型接口和未知路径都可参与。`settings` 是同一请求快照中的宿主运行设置，
插件改写后的设置用于认证、[客户端识别与版本检查](../../../../../docs/api.md#codex-客户端版本检查)、正文解压及执行。
`require_codex_client` 和两个最低版本设置仅对 OpenAI 生效。开关控制是否拒绝无法识别的客户端，最低版本独立生效。`timeout_ms` 默认取宿主 HTTP 超时，
插件可改写或用 `None` 清除；终端按有效值执行，不恢复宿主默认值。宿主快照不可用时 `settings` 为 `null`

`POST /v1/chat/completions` 在 HTTP 挂载中保留 Chat 请求与 Chat JSON/SSE 响应视图，目标协议转换由选中的 Provider 处理。自行按 URI 筛选、改写或分派模型请求的 HTTP 插件，
需要将该路径包含在自身匹配范围内；只匹配 `/v1/responses` 不会覆盖 Chat

`HttpCall.settings_sources` 返回 `config_revision`、宿主 `host` 基线、运行设置的 `overrides`、Key 作用域的 `execution` 与 `http_timeout`。
每条改写记录含 `instance_id`、`order` 和 `value`；来源由宿主记录，修改查询结果不会写入设置。
宿主比较提交前后的值，仅记录实际改变的设置项；同值赋值不新增改写记录。每个顶层设置项整体替换，`false`、`0`、
空映射及合同允许的 `null` 都是值，不进行隐式深合并。改写只属于当前调用，不修改持久设置

`HttpBody::read` 按需读取数据帧或 trailers；`map_frames` 包装上传或响应。透传只搬运句柄，保留原始分块、trailers、
request/response extensions 与连接升级状态。上传转换使用单帧有界管道；下游可在上传完成前返回响应，剩余生产随响应正文驱动，
提前拒绝不要求继续读完整个上传。每次调用最多保留 16 个活动上传管道，写入 EOF、显式关闭或消费端退出即归还名额。
读取、发送和生产都随父调用取消，不启动脱离调用的生产任务

取消一次宿主正文读取的等待不会丢帧，再次读取继续原操作；有未完成读取时转交 `HttpBody`，SDK 按输出背压保留该读取并转发剩余正文。宿主正文按需分块读取，每次最多 256 KiB。转发时由 SDK 按输出信用切分，保持数据与 trailers 的顺序

`HttpResponse::new` 创建短路结果。`next` 返回响应后可改写状态、headers 或包装正文；返回响应头不代表流已结束。
`host.middleware.next` 与 `host.http.body_*` 复用当前调用的 HTTP 资源池；已消费的 next 或正文句柄不能再消费一次。
读取 EOF 或转交正文会消费读取句柄；SDK 在 EOF 后继续读取返回 `None`，重复关闭不发起 RPC。
`body.close().await` 只关闭正文，仍可替换正文并返回原响应；响应部件保留到返回响应或调用资源池释放。
命中绑定后，实例不可用或处理失败即终止当前调用。宿主不会替插件调用 `next` 或重放下游

`host.admin().dispatch(request)` 使用 `client::HttpRequest` 在进程内分派相对路径，复用路由、HTTP 中间件及惰性正文

- **关联**　`HttpCall.call_id`、`parent_call_id` 标识父子关系，`context.request_id` 串联请求。子调用沿用冻结计划，跳过所有发起祖先实例，最多 4 层
- **身份**　[管理请求](#调用宿主管理接口)用宿主签发的身份与系统审计，外部头无效。模型请求仍须 Key 限定范围与结算
- **设置**　`HttpRequest.settings = null` 继承快照及显式改写，传对象逐项比较替换。同级互不回写。换 Key 后重算画像及限额，运行设置改写仍有效，Fast、Key 限额和模型超时改写只属原 Key
- **回收**　主动分派计入父模型请求副作用，避免透明重放。父调用取消终止等待及读取，已转交正文不因父 RPC End 中断。消费完自动释放，提前结束用 `body.close().await`

#### 自定义 WebSocket 会话

HTTP 中间件可调用 `call.upgrade(protocols, handler).await` 接管当前请求，返回仍经过外层 HTTP 中间件。
`protocols` 按插件给出的顺序与客户端协商子协议；握手不合法或当前请求不支持升级时明确失败。
默认路由不会再执行，路径选择、认证、协议解析及每条消息产生哪些模型调用由插件处理

`handler` 接收 `WebSocketSession`，使用 `receive().await` 读取完整消息，复制 `sender` 后可在接收等待期间独立发送。
在 `select!` 中取消一次 `receive` 等待不会丢弃消息，下一次等待继续同一次接收。
`close(code, reason).await` 发送关闭帧；处理函数返回、失败、插件退出或客户端断开时，宿主回收连接与调用资源。
会话的收发也经过已冻结的 `websocket` 消息组合，主动写入与接收不共享跨等待的独占锁

握手受初始调用期限约束。成功返回响应头后，会话持有同一发布代次及父调用，直至连接或资源终结；
101 正文完成不会取消会话。外层中间件替换响应会丢弃未提交的会话，改变已选择的升级状态码会被判为无效响应。
一个会话可通过捕获 `call.host` 发起多个独立模型执行；模型关联、用量和费用仍归各自执行所有

#### 下游 WebSocket 消息

`WebSocketCall` 提供连接 ID、握手完整 headers、`direction`、原始 `message`、单次 `next`、`sender` 和取消信号。
默认投递双向文本、二进制、Ping、Pong 和 Close 消息。
`WebSocketPayload` 透传时保留句柄，无需读取或复制正文。句柄每次 `read().await` 最多返回 16 MiB，
较大的消息可分多次读取。插件需要完整内容时可调用 `collect().await`。
不再使用的句柄通过 `payload.close().await` 释放；读取到 EOF 或转交消息也会消费资源。
取消一次读取等待后可继续读取；未完成的读取须先继续消费或关闭，直接转交该消息会报错，避免静默丢弃在途正文。
单次调用最多保留 16 个未消费的消息正文，达到容量后需先消费或关闭已有句柄

清单的 `websocketErrorCodes` 非空时，宿主只为原生 Responses 下行文本中 `type: "error"` 且 `error.code` 精确命中的消息调用该插件。匹配使用进入 WebSocket 中间件链时的客户端可见错误码，链内改写不会重新选择订阅。入站消息、普通输出、其他错误和插件接管的自定义协议会话均跳过该订阅，同一挂载的其他插件按各自声明执行

`next.run(message)` 返回可继续修改的 `Option<WebSocketMessage>`；返回 `None` 丢弃当前消息。
`sender.send(message).await` 是当前连接的直接写入能力，等待实际 transport 完成，不递归进入消息中间件。
入站插件在响应进行中仍可处理未知控制消息并主动回写；是否转发到上游及其协议语义由插件决定。
消息正文可改写，实际写入、错误和取消事实由连接 owner 记录，丢弃消息不会记作写入成功

Ping 的自动 Pong 与关闭握手属于底层 WebSocket 协议事实；插件观察消息时，transport 可能已经产生应答。
重写消息不能撤销已经发生的发送。文本必须是 UTF-8，控制帧长度和关闭格式仍遵守 WebSocket 协议。
每条消息组合有独立 RPC 期限；自定义会话持有一个受管流式调用。连接结束会取消仍在处理的消息与发送

#### 上游出站准备

`outbound` 在 Provider 完成请求序列化后、提交发送前执行；无绑定或未命中范围时保留原生请求构造，不进入出站准备链。
`OutboundCall.request` 包含
`head.target`、Provider 已生成的完整 `head.headers` 和二进制 `body`；`target` 为 `Http { method, uri }`
或 `WebSocket { uri }`，不能在准备过程中切换传输类型。HTTP 正文是已经序列化、完成内容编码的实际字节，
插件自行处理压缩与 `Content-Encoding` 等头部的一致性；宿主不解码正文、补回字段或修复请求

内置转发在出站准备前，仅为已识别的互联上游组装 `X-CPR-Route`，向普通模型上游剥离。
插件改写目标或自行实现转发时，负责在互联节点间保留并维护路径，在最终模型上游前移除该头；宿主不在插件返回后重新判断或修复互联链路

`OutboundCall.metadata` 含真实请求、Client Key、分组、Provider、模型、账号及 attempt 序号。`metadata.account_relation` 在[同一 attempt](#模型请求与-attempt) 的多次准备中不变

- 仅返回请求。修改 URL、认证头或正文不改租约、凭据版本及计费归属。宿主不从最终字节重建模型、选号或续接事实，相关业务改写须在 request / attempt 保持一致
- 头部保留重复项及原始字节，正文不经 JSON 编码。reqwest 缺 `Accept` 时自动发 `Accept: */*`，不可禁用
- 遵守原生 transport 的编码与目标约束。xAI 仅限固定官方推理端点。原生 WebSocket 在发送前拒绝非 ASCII 握手头值

`next.run(request)` 只进入下层准备链并返回完整请求，不打开连接、不发送消息；外层仍可修改返回值。
所有外层处理结束后，Provider 才把结果交给 transport 发送。插件错误、非法传输值或正文超限在原生发送前结束，
不自动跳过、重放或切换传输；取消、请求截止与回调资源沿用当前 attempt

身份策略可在 `request` / `attempt` 读取原始输入，以真实 Key 与账号标识调用私有状态服务维护映射，
再在 `outbound` 自行改写完整请求中的身份及关联字段。UUID 生成、并发创建、持久化、会话与缓存标识派生均由插件负责；
通用中间件层不解释 installation ID、device ID 等策略字段，也不在插件输出后重新派生业务字段

WebSocket 的 `body` 是准备发送的一条完整 UTF-8 文本消息，`headers` 和 `uri` 是候选 opening。
新响应链按出站改写产生的 URI / 握手头差异分区，精确续接仍使用持有原响应链的连接。
复用连接时不能改写已发生的握手；宿主不为插件主动重连、重放消息或重建续接。
插件需要握手身份与消息内容一致时，应结合实际连接与续接语义选择改写

```rust
use gateway_plugin_sdk::client::{OutboundCall, PluginBuilder};

let plugin = PluginBuilder::from_json(manifest_json)?
    .middleware(|call: OutboundCall| async move {
        let mut request = call.next.run(call.request).await?;
        request.head.headers.retain(|header| header.name != "x-optional");
        Ok(request)
    })?
    .build()?;
```

该处理器的清单声明 `middleware.version: 7` 和 `stages: ["outbound"]`，不需要单独注册网络发送方法。
当前内置 Provider 接入其模型执行所用的 HTTP 与 WebSocket 文本发送边界；OAuth、额度刷新等后台网络不属于模型出站准备

#### 模型请求与 attempt

`middleware` v7 在 `RequestCall.request.head.account_relation` 和 `OutboundCall.metadata.account_relation` 提供只读的账号关系。
`request` 尚未选号，值为 `unknown`。每次 `attempt` 取得账号租约后独立判断，即使通过 `omitBodyAt` 省略正文也会收到该字段

| `gateway_plugin_sdk::call::middleware::AccountRelation` | 线协议值 | 含义 |
| --- | --- | --- |
| `Same` | `same` | 选中账号与已知归属一致 |
| `Different` | `different` | 选中账号与已知归属冲突，插件可据此识别换号 |
| `Unknown` | `unknown` | 缺少可比较的归属，包括首次建立绑定、只有缓存选号提示等情况 |

宿主先核对原生续接记录、请求状态和 Provider 会话，任一明确归属冲突即为 `different`。OpenAI 会话记录了 OAuth 身份时也会核对该身份。
没有明确状态归属时才比较选号前的会话绑定。例如首次绑定 A、因额度耗尽迁移到 B、继续使用 B，依次得到 `unknown`、`different`、`same`。
临时分流若保留 A 的主绑定，回到 A 时得到 `same`。这个字段不记录上次成功发送的账号，也不授予复用上游状态的权限

`RequestCall.request.head` 含完整 Client Key 与分组归属。OpenAI 在 request 改写正文后，按所选账号与上游模型应用 Fast 策略。attempt 可再改写，终端不重复应用

`append_header` 在两阶段添加的头均可出站，勿放内部或下游专用标记。改头不改变真实账号租约、凭据版本或计费归属

| 平台 | 头部合并 |
| --- | --- |
| OpenAI、xAI | 插件同名头覆盖账号及画像默认值，多值按插件顺序保留。认证、Cookie、会话头无特殊保护 |
| xAI 明确换号 | 合并后清理 `traceparent`、`tracestate`、`sentry-trace`、`baggage` |
| [Antigravity](../../../../../docs/api.md#antigravity-客户端原生生成) | 网关生成账号、画像和传输头。换号清理已识别追踪头，其余保留多值与字节 |

request 阶段 `request.head.settings` 为当前有效设置，含 `client_limits` 及以下字段

- `fast_mode`　`null` 按[有效分组](../../../../../docs/api.md#6-账号分组)解析，`default` 跟随客户端。`enabled`、`ultrafast`、`disabled` 优先于分组。不改则不新增覆盖，改回 `null` 恢复分组，其他改写仅覆盖当前 Key
- `runtime`　宿主设置快照，画像已合并 Key 设置。可改映射、画像、调度、位置与计价
- `timeout_ms`　默认 `null` 不限总时长。自请求起点计时，改写不重置，`0` 即到期。HTTP 与 RPC 期限独立

SDK 仅在对象变化时完整替换，不深合并。`false`、`0`、空映射与允许的 `null` 均有效。线协议仅省略 `next.settings` 表示保留，显式 `null` 被拒。插件按入站顺序读取前层结果，终端执行前按同代配置重算，不发布全局配置

该视图在认证和首次协议解码后生效，不重做版本准入与解压校验。更早的改写使用 HTTP 请求的 `settings`

- **来源**　`request.head.settings_sources` 沿用相同结构。`execution.input` 为进入当前 Key 作用域时的有效值
- **Responses**　终端按改后上限重新解码正文。attempt 的 `settings` 为 `null`，不能重做准入
- **原生 WebSocket**　Responses 每轮读取最新快照，重新认证并解析 Key 策略，保留握手时的显式改写。已开始执行的请求沿用冻结值

**[Chat Completions](../../../../../docs/api.md#chat-completions-请求)**　`request.head.endpoint` 为 `/v1/chat/completions`，`protocol` 为 `chat_completions`

1. request 与 attempt 保留 Chat 正文。改写后按 Chat 合同解码，选路前不把 `messages` 转成 Responses `input`。API 固定下游流模式，request 不得切换
2. 选号后 Provider 直接转换为目标协议，`outbound` 读取转换结果
3. 回程直接生成 Chat JSON 或 chunks，再经响应挂载与 API 交付校验。同一挂载边界保留原始字节

**Messages**　`protocol` 为 `anthropic`。生成用 `/v1/messages`，计数用 `/v1/messages/count_tokens` 和 `count_tokens` 操作。原生只选同协议账号。转换及回译由插件负责，宿主不修复输出或补偿状态

中间件可读取和改写完整请求、响应 headers、正文与响应帧，也不按字段名称过滤认证、Cookie、会话或连接头。
该能力遵循[完整信任](manifest.md#完整信任)边界；类型、HTTP 格式、大小及资源生命周期仍需符合合同

默认情况下，`request` 和 `attempt` 均接收完整正文。`omitBodyAt` 可选择这两个挂载中的任意已声明阶段。命中时，宿主保留正文并发送空的 RPC payload，插件看到 `request.head.body_omitted == true` 和空的 `request.body`。真实空正文在完整投递时的标志为 `false`。请求 ID、headers、实际账号、尝试序号等元数据按原阶段提供，响应仍可通过 `next` 读取

`request.body` 是只读共享的 `Arc<Vec<u8>>`。用 `request.body.as_slice()` 读取原始字节，按以下方式修改正文

- `request.body_mut()` 返回可修改的 `Vec<u8>` 引用，共享时才复制。修改后还原为原始字节，`next` 仍使用 `MiddlewareRequestBody::Preserve`，由宿主把当前正文交给下一层
- `request.replace_body(bytes)` 明确提交完整替换，即使新内容与原文相同。`request.replace_body(Vec::new())` 明确清空正文，在本层省略正文时同样生效

模型路由和模型中间件共用请求头大小限制。最多 128 项，头名最多 128 字节，单个原始值最多 16 KiB，名称和值合计最多 64 KiB。
路由上下文中，标准 Base64 值按解码字节数计，其他值按原字符串字节数计，均保留原文。HTTP 语法由使用头部的边界校验

模型中间件读取单个正文事件的上限为 8 MiB，封装开销另计。调用方指定的读取预算不足时，宿主保留当前事件供重读。
Header 修改采用增量 remove/append，保留合法多值。`MiddlewareBody::map_frames` 复用会话的流控和唯一终态

改写后的 `SseEvent` 必须恰好包含一个完整 UTF-8 SSE 帧，直到结束空行。一个事件可以有多行 `data:`。单次返回多个事件、缺少帧边界或带有下一帧的部分字节，都会在交付前被拒绝。

`response.metadata` 提供 Provider、实际模型、账号、上游请求 ID 和账号选择观测。无账号端点的 `provider_account_id` 为 `None`。
`response.body.with_facts()?.inspect_frames(...)` 或 `.map_frames(...)` 通过 `frame.facts` 读取完整事件快照；纯事实帧可没有正文。
快照按需读取，未开启读取或未消费正文时不复制事件载荷；来源帧完成后对应句柄失效。
修改快照不会改变宿主确认的原执行事实，响应改写仍通过 headers、正文和受管调用完成

`next` 和模型子调用返回的 `PluginFault` 保留错误分类、消息、发送状态、HTTP 状态及 `details`。
错误详情可包含上游 type / code、请求标识、原始错误、重试提示、诊断、连接和续接恢复事实。
通过 `PluginFault.response` 读取上游响应状态、原始 Content-Type、多值头和正文，字节按[错误帧合同](../README.md#帧与会话)传输。
公开服务的 `ServiceError.details` 保留跨进程错误详情。嵌入 JSON 的错误响应使用标准 Base64 表示 Content-Type、头值和正文。错误快照供插件读取，宿主继续持有原错误处理重试、发送与账本事实

**不改写就 1:1 保留**：同一网关处理边界上，默认 `next.run(request)` 保留原始正文、未修改的 header 和响应流字节及顺序。
只读取正文时，SDK 不复制或逐字节比较原文，调用 `next` 时也不回传正文。
只观察响应可使用 `response.body.inspect_frames(|frame| { /* 读取，不修改 */ })?`，保留来源信封、背压和取消语义。
这一保证比较插件前后的同一边界，Provider 自身的协议适配、两次调用的随机值和网络分段不在比较范围内

`request.declare_capabilities(CapabilityDeclaration { handled, required })` 须随单次 `next` 显式替换正文。仅限 Responses 或 Messages 生成请求的 request 阶段。HTTP 与 WebSocket 同规，按各自协议从正文重新提取事实，不扩展协议或流模式

- `handled` 仅列改写前存在且已移除的 `tools`、`vision`、`reasoning`、`json_schema`。插件负责转换提示词并还原普通、流式及错误响应
- `required` 只增补上游需求。未承接或重新加入正文的功能仍约束路由
- 拒绝空声明、重复、两组交叉及 attempt 声明。不可豁免原生续接，也不改变租约及真实发送归属

```rust,ignore
use gateway_plugin_sdk::call::middleware::{CapabilityDeclaration, RequestFeature};
// 将 JSON Schema 转为提示词前保留原 schema，响应返回时按它验证并还原。
request.replace_body(convert_schema_to_prompt(request.body.as_slice())?);
request.declare_capabilities(CapabilityDeclaration {
    handled: vec![RequestFeature::JsonSchema], required: vec![],
});
let response = next.run(request).await?;
restore_and_validate_response(response).await
```

仅实现中间件时也可使用轻量的 `MiddlewarePlugin`；需要与管理或其他方法组合时使用
`PluginBuilder`，两者复用相同的类型化调用与结果合同

### 扩展的组合边界

`request middleware → 选路与选号 → attempt middleware → 内置上游、upstream_adapter 或 provider`。响应逆序返回。终端处理器不得再调 `next` 或换号重试

| 工作 | 组合方式 |
| --- | --- |
| 请求头／正文改写、提前拒绝、响应头处理 | `middleware` 包裹一次 `next.run(request)` |
| 响应逐帧转换、观察 | 返回惰性 `map_frames` / `inspect_frames`，不能在 `next` 返回时就把流视为结束 |
| Provider 已生成请求的最终 URL、头部或字节改写 | `outbound` 返回最终请求，Provider 随后发送 |
| 内置上游的路径、协议编码、错误及用量解析 | `upstream_adapter` 终端，复用已选账号和原生结算 |
| 独立平台的账号、目录、协议与自定义端点 | [`provider`](providers.md) 终端，插件处理标准模型调用或 HTTP 与 WebSocket 请求 |
| 账号代理、默认凭据注入、网络发送状态 | 宿主网络外层，普通 HTTP 与账号 HTTP 共用发送和正文资源实现 |
| 路由、调度、重试决策 | 各自的决策端口，Core 保持最终裁决和预算 |
| RPC Credit、取消、流关闭、WebSocket 续接 | 会话及资源生命周期，不作为可重排的中间件 |
| 终态观察、管理与维护 | 对应的观察／管理／维护入口，不嵌入请求 `next` 链 |

### 模型目录

独立平台用 [`ProviderRegistration.models` 和目录发布接口](providers.md#管理账号和目录)声明模型，无需构造 `adapter_id`

`model_catalog` 仅支持 v2，在 registration 阶段通过 `model_catalog.register` 一次提交
`ModelCatalogRegistrationV2 { aliases, models }`，不接受请求级 binding。
返回值必须同时包含 `aliases` 和 `models`，没有对应条目时使用空数组。
`aliases` 的每条 `ModelAlias { id, provider, model }` 定义公开 ID、Provider 标识及直接上游目标。此处接受合法的 Provider 标识，目标能否执行取决于宿主注册的 Provider、模型及账号资格。
别名条目重复、目标不存在或 Provider 未注册不阻止宿主快照发布。
请求按发布顺序取首个匹配条目，插件别名优先于静态映射，目标直接用于上游选路，不递归展开别名或目标上的静态映射

```rust,ignore
use gateway_plugin_sdk::call::catalog::{ModelAlias, ModelCatalogRegistrationV2};
let plugin = PluginBuilder::from_json(include_bytes!("../../plugin.json"))?
    .model_catalog(ModelCatalogRegistrationV2 {
        aliases: vec![ModelAlias {
            id: "team-default".into(), provider: "openai".into(), model: "gpt-target".into(),
        }],
        models: vec![],
    })?
    .build()?;
```

有效目录、路由和目标能力随同一个不可变快照发布，`/v1/models`、详情、原生目录和 `host.models.list` 共用该事实及现有 Key／账号模型范围。
目标存在时，别名复用目标的可公开对象；禁用后新请求不再使用该别名，在途请求持有旧代次。
已启用的目录实例恢复失败时，宿主暂时隐藏并拒绝本进程上次发布时归属该实例的模型名和别名，直到实例恢复或停用。
别名仅表达直接映射，动态选择可组合 `model_router`；实际路由仍须通过宿主的权限和能力校验，不提供多目标虚拟模型注册合同

`models` 的每条 `AdaptedModel { id, adapter_id, features, max_output_tokens, presentation }`
声明一个受管适配器提供的公开模型，不要求内置 Provider 的原生目录存在同名条目

- `adapter_id` 必须指向同实例已绑定的 `upstream_adapter`，Provider、生成协议与非空账号集合取自该适配器声明
- 适配器及 binding 的模型范围必须覆盖 `id`；带 Key／账号组条件的适配器不能贡献静态目录，不能丢弃这些条件扩大可见范围
- `features` 使用 `RequestFeature`，为生成操作声明工具、图片输入、推理或 JSON Schema 支持。与原生模型同名时，宿主按本次操作和账号分别判断能力。例如，适配器声明生成能力不会让该账号获得同名模型的 Token 计数能力
- `presentation` 是独立通用画像，字段见 `call::catalog::ModelPresentation`；省略的布尔能力为 false，未声明推理档位不补猜
- `presentation.reasoning_summary` 独立声明 `reasoning.summary` 参数支持，默认 false；推理档位不代表摘要能力，只有能够处理该参数的适配器才声明 true，客户端目录相应使用 `auto` 或 `none` 作为摘要默认值
- 同名条目可关联不同账号，但 Provider、能力及画像须一致，账号集合不能重叠，也不能与插件直接别名同名，以免展示与实际选择产生歧义
- 别名与适配模型每实例合计最多 256 条，注册响应载荷最多 64 KiB；目录与适配器随同一代次发布，账号最终资格取当前 Key、分组及账号模型政策的交集

清单须显式声明 `model_catalog.version = 2`，可使用上述 `.model_catalog(...)` 固定目录，
或通过 `PluginBuilder::on(methods::MODEL_CATALOG_REGISTER_V2, handler)` 返回 `TypedReply<ModelCatalogRegistrationV2>`。

Codex 客户端目录保留 Provider 的完整原生对象。对于通用画像，当前账号范围内的同名适配模型使用插件声明的 `presentation`，
包括 xAI 这类由宿主转换的目录。仅由插件提供的可见模型按声明顺序追加到所属 Provider 的条目之后。原生目录读取失败时返回错误。
适配模型的 wire 模型名、协议编解码及摘要由插件负责，宿主只使用公开 ID、能力和账号范围参与现有选号，不生成请求正文或转换历史

### 重试决策

`retry_policy` v2 固定绑定 `retry` 阶段，故障策略只能为 `reject`。使用 `methods::RETRY_DECISION` 处理 `RetryDecisionRequest`。
输入包含失败分类、必要状态码、发送状态、attempt 序号、Provider／上游模型、剩余路由次数和期限，以及 `allowed_actions`。
不发送账号凭据、请求正文或上游错误转储。路由次数不等同于 Provider 自有传输恢复预算

返回 `RetryDecision::Delegate`、`Stop` 或 `Retry`。Core 仅在允许动作包含 `Retry` 时继续已经选定的恢复路径；
不能指定账号、延迟、目标或提高预算。响应已交付、发送不明确、外部副作用及续接绑定等既有安全门不可绕过。
Core 处理建立响应流前与流中的失败，并在策略返回后再次检查期限、取消和副作用

```rust,ignore
use gateway_plugin_sdk::{client::TypedReply, call::policy::RetryDecision};
let plugin = PluginBuilder::from_json(include_bytes!("../../plugin.json"))?
    .on(methods::RETRY_DECISION, |call| async move {
        let decision = if call.request.upstream_status == Some(429) {
            RetryDecision::Stop
        } else { RetryDecision::Delegate };
        Ok(TypedReply::new(decision))
    })?
    .build()?;
```

按 binding 顺序、插件 ID、实例 ID 确定委托链，首个非委托决定交给 Core 处理。整条链共享匹配实例中最大的重试阶段预算，并受请求剩余期限约束；单个实例同时受自身声明预算约束。未声明时使用默认的 2 秒，预算规则见 [并发与期限](../README.md#并发与期限)。
只有明确的 `Delegate` 才继续询问后续实例。全部委托或没有匹配绑定时，Core 沿用已计算的决定。
实例不可用、超时、调用失败、额外二进制载荷、无法解码或要求未获准的重试均停止恢复。宿主保留原始上游错误，并在诊断中区分策略故障与主动停止。
middleware 的 `next` 最多调用一次，重试与额外模型执行通过独立调用创建

### 路由、调度与观察

`policy.route_model` 和 `policy.schedule_account` 只提出决定，宿主随后复核 Key 规则、模型能力、账号资格和租约

#### 模型路由

用 `methods::ROUTE_MODEL` 处理 `ModelRouteRequest`。匹配顺序按绑定顺序、插件 ID、实例 ID 确定。宿主只向匹配的插件投影操作、协议、公开模型、可用 Provider、请求头和原始正文

- `Unhandled` 继续询问后续插件。全部未处理或无匹配时进入内置路由
- `Route` 指定 Provider 或目标模型，至少填写一项。Core 复核路由范围、模型与权限
- `Reject` 主动拒绝。命中后实例不可用、超时、调用失败、回包无效或目标越界均终止路由

#### 账号调度

在 `contributes` 声明 `"scheduler": {"version": 6}`，用 `methods::SCHEDULE_ACCOUNT` 注册处理器。[调度绑定](../../../../../docs/api.md#能力绑定与范围)使用 `scheduling` 阶段，`failurePolicy` 只允许 `reject`

调度绑定范围不得重叠，每轮最多调用一个匹配实例一次。未匹配时走内置选号。命中后，插件可主动返回合法的 `Delegate { rules }` 委托宿主选号。租约争用或排队唤醒可能让同一次尝试重新评估

[`call::policy::AccountScheduleRequest`](../src/call/policy.rs) 含 `request_id`、`attempt_index`、`provider`、可选的 `model` 和本轮全部 `candidates`。宿主已按 Key 范围、模型权限、账号状态和原生续接归属收窄候选，保留可等待的账号

- `available` 表示能否立即尝试申请租约，实际准入仍须复核队位和容量
- 候选含权重、并发和可选的最近启动时间、额度、失败率（`failure_rate_basis_points`）与首次输出延迟（`first_output_latency_ms`）。缺值由插件处理，无需逐账号查询或另查管理队列

每个候选的 `session_bound` 表示它是否为 Provider 已查到的本次会话绑定账号。仅匹配缓存偏好不算会话绑定。`role` 表示本轮选号如何使用它：

| `role` | 含义 |
| --- | --- |
| `ordinary` | 普通候选 |
| `preferred` | 内置选号优先考虑，允许选择其他账号。xAI 的会话偏好由评分得出，不表示已有持久绑定 |
| `follow_only` | 委托内置选号时只跟随这个绑定账号，插件仍可显式选择其他合格候选 |
| `pinned` | 本次尝试已固定账号，例如原生续接；插件不能改选其他账号 |

关系只标在本轮可见候选上，繁忙不抹去关系，候选中没有绑定标记也不能断定是新会话。角色不授予账号资格，不代表已取得租约

处理器用 `TypedReply::new(decision)` 返回一个 `AccountScheduleDecision`。决定只放在 JSON 结果中，二进制载荷 `payload` 必须为空

| 决定 | 行为 |
| --- | --- |
| `Pick { account_id }` | 指定本轮 `available: true` 的候选，仍受固定归属约束 |
| `Delegate { rules }` | 必传 `Vec<AccountScheduleRule>`，整组生效后按亲和、插件评分、内置权重与调度策略选号。`"rules": []` 表示本轮不追加约束 |
| `Reject` | 返回 `{"decision":"reject"}`，主动拒绝请求并终止选号 |

例如，同轮排除 `acct_a`，延迟 `acct_b` 250 毫秒，给 `acct_c` 80 分。没有亲和命中时优先选择可用的 `acct_c`。它忙碌时，其他可用账号仍可参与

```json
{
  "decision": "delegate",
  "rules": [
    {"account_id": "acct_a", "action": "exclude"},
    {"account_id": "acct_b", "action": "delay", "delay_ms": 250},
    {"account_id": "acct_c", "action": "score", "score": 80}
  ]
}
```

- **格式**　`Pick`、`Delegate` 和 `rules` 中的每条规则都拒绝额外或拼错的字段，动作须为 `exclude`、`delay` 或 `score`。例如 `pick` 带 `rules`、`exclude` 带 `delay_ms`、`delay` 把 `delay_ms` 写成 `delayMs` 均解码失败
- **校验**　只接受本轮候选 ID，每个 ID 最多一条规则。越界、重复或 `Pick` 选中不可用账号时，Core 判定为策略故障，整组规则均不生效
- **故障**　匹配到的实例不可用、调用失败、超时、回包带非空二进制载荷或决定无法解码时，宿主以策略故障终止选号，诊断分类为 `account_policy_unavailable`，不转交内置策略、后续插件或备用平台
- **评分**　`Score { account_id, score }` 只接受 0 到 100 的整数，未评分按 0。只比较当前可用且未被排除或延迟的账号，先处理既有亲和命中，再取最高分，同分沿用内置权重与调度策略。评分仅本轮有效，不改变排队目标、优先级范围或账号配置
- **排除**　`Exclude { account_id }` 仅约束本轮立即选择、亲和重选和等待范围。全部候选或必须跟随的账号被排除时，宿主拒绝请求，诊断分类为 `account_policy_filtered`。复评从原授权范围和请求排除集重新计算
- **延迟**　`Delay { account_id, delay_ms }` 接受 1～4294967295 毫秒（`NonZeroU32`）。接收节点按请求、尝试、Provider 和账号隔离，用单调时钟从收到新延迟决定时重新计时。省略或排除该账号均保留未到期延迟
- **复查**　延迟中的候选可等待，再次投影为 `available: false`。所有候选均在延迟中时，宿主继续复查资格，等延迟到期或出现未延迟的候选再调用插件。允许分流时，即使已在其他账号排队，也会按允许范围内最早的到期时间复查
- **期限**　延迟可重复，受原[账号排队时限](../../../../../docs/api.md#并发与排队)和请求期限约束。等待不占账号租约、不计账号 RPM、不增加尝试次数。跨请求节奏和恢复条件由插件维护，设置通过自身 `configurationSchema` 或管理页面提供

#### 请求观察

`observer` v2 通过 `methods::OBSERVE` 接收 `call::observation::Event`，固定绑定 `observation/observe`。
每条绑定以 `event` 选择 `request_completed` 或 `websocket_response`，可分别配置请求范围；同一实例每种事件至多一条绑定，两类绑定使用相同 `order`。
事件选择只决定是否投递，不裁剪字段

- `Event::RequestCompleted` 包含一次最终请求事实，`terminal` 与 `usage` 始终存在；用量、费用与耗时的缺失值表示宿主没有该事实，不等于零
- `Event::WebSocketResponse` 观察实际上游 WS 事件，原始帧放在 `TypedCall.payload`，元数据放在 `request`；序号在请求内单调递增，有界队列丢弃可能产生间隔

两类事件共用 `observer.observe` 及处理器，计划在请求开始时冻结。观察超时、过载或失败不影响响应，返回值不改帧或计价。改写响应使用洋葱中间件

- **顺序**　WebSocket 事件按请求保序。完成事件最多派发一次，无需等待队列排空
- **预算**　同代 WebSocket 观察队列共享 `RpcLimits.maximum_observer_queue_bytes`，范围 1 字节至 16 MiB，默认 1 MiB。按原始消息字节占用，同批订阅交付完毕后释放
- **溢出**　容量不足时丢弃并计数。累计 1、2、4、8 等次时记录原因与限额

```rust,ignore
use gateway_plugin_sdk::call::observation::Event;
let plugin = PluginBuilder::from_json(include_bytes!("../../plugin.json"))?
    .on(methods::OBSERVE, |call| async move {
        match call.request {
            Event::RequestCompleted(request) => record_completion(&request),
            Event::WebSocketResponse(response) => record_frame(&response, &call.payload),
        }
        Ok(TypedReply::new(Empty {}))
    })?
    .build()?;
```

`Handshake`、`Message`、`Frame` 和 `PluginFault` 的调试输出隐藏配置、载荷与错误正文；插件自己的日志同样不能输出凭据或完整请求

## 状态、日志与迁移

| 入口 | 规则 |
| --- | --- |
| `state[]` | 声明命名空间、`schemaVersion`、JSON schema、记录及字节配额 |
| `host.state()` 的 `get`、`put`、`delete` | 经 `host.state.get/put/delete` 绑定当前实例、制品和 schema。新建要求键不存在，更新和删除须精确版本。仅限插件状态，不能替代宿主事务 |
| `plugin.state.migrate` | 不兼容时宿主停用并排空旧会话。分批暂存，插件逐项返回 keep、replace 或 delete。全部完成才原子提交配置与状态，失败丢弃暂存 |
| `host.logs().record(request)` | 经 `host.log` 提交固定事件名、级别及有界字段。宿主脱敏限速，`recorded: true` 仅表示交给有界日志任务 |

日志、状态及其他回调资源随父调用结束失效

## 管理页面、公开入口与 CLI

`PluginBuilder::management` 同时冻结 `ManagementRegistration` 并绑定 `management.handle`。请求元数据在控制参数，
原始 HTTP 正文在二进制载荷；响应同样分离。`ManagementRequest.headers` 完整保留原始请求头，
`ManagementResponse.headers` 可显式覆盖宿主默认响应头；两者使用 `MiddlewareHeader`，保留重复项与非 UTF-8 值。
宿主只校验 HTTP 语法，不按 Cookie、Authorization 等字段名称裁剪。账号操作通过宿主账号接口执行，
资源由调用参数选择，不在路由注册中固定 Provider

页面运行在隔离 iframe 中，静态资源必须同时出现在清单 `resources` 和管理注册中。标记为公开的资源及一次性
票据回调按注册内容开放；`management.callback` 使用 `public_management` 阶段，与其他处理器共用宿主回调

宿主自动注入尺寸监听与上报脚本，为 `body` 设置扣除页面头部和外侧留白后的最小高度，整页滚动由管理端承接。
插件无需调用 resize、发送尺寸消息或安装桥接依赖；Vue 等框架的根容器需要延续最小高度时，使用普通 CSS `min-height: inherit`。
页面使用自然文档流，内容增加或减少时自动同步高度；不使用 `100vh`、`height: 100%`、整页固定定位或内部滚动容器代替文档流。
编辑器、日志等局部区域可自行限高滚动，脱离文档流的浮层不会用于撑高页面

### 页面宿主桥 v2

宿主注入只读的 `window.codexProxyPlugin`。`request({ method, path, query?, contentType?, body?, signal? })` 只能访问当前版本
已注册的管理路由，可用 `AbortSignal` 取消等待，返回 `{ status, contentType, body: ArrayBuffer }`；`callbackTicket({ path, ttlSeconds })` 为已注册
回调签发 1–600 秒的一次性地址；`resourceUrl(path)` 只解析同一制品已注册的非 HTML 资源。`theme` 为当前
`light` / `dark` 值，变化时触发 `codex-proxy-themechange`。管理请求不能指定其他实例、制品、版本、URL 或请求 header

需要跳转到外部页面时，在插件页面的用户点击处理器中调用 `openExternal(url): Promise<void>`。
地址必须是绝对 HTTPS URL，不能包含用户名或密码。宿主展示目标主机名和非默认端口，管理员可打开新标签页、复制链接或取消。
Promise 成功只表示宿主已接受确认请求，不代表链接已打开；无用户操作、地址无效或已有链接待确认时，请求会被拒绝。
切换页面会关闭确认框。插件需要适配缺少此方法的宿主时，先检查 `typeof window.codexProxyPlugin.openExternal === 'function'`

沙箱禁止原生表单提交。点击提交按钮后，宿主在表单校验通过时派发页内 `submit` 事件。插件在点击处理器中调用 `preventDefault()` 可取消这次提交。

普通模型请求使用标准 `Response` 接口：

```ts
interface PluginModelsBridge {
  responses(input: {
    clientKeyId: string
    body: Record<string, unknown>
    signal?: AbortSignal
  }): Promise<Response>
}

interface CodexProxyPluginBridge {
  readonly version: 2
  readonly models: PluginModelsBridge
}

declare global {
  interface Window {
    readonly codexProxyPlugin: CodexProxyPluginBridge
  }
}

const controller = new AbortController()
const response = await window.codexProxyPlugin.models.responses({
  clientKeyId: selectedClientKeyId,
  body: { model: 'gpt-5', input: 'Hello', stream: true },
  signal: controller.signal,
})
if (!response.ok)
  throw new Error(await response.text())
for await (const chunk of response.body!) {
  // chunk 是原生 Responses JSON 或 SSE 字节流的一部分。
}
```

页面通过已注册管理路由调用 `host.keys.list` 和 `host.models.list`，用 `clientKeyId` 选推理身份。桥不接受 Key 原文、任意 URL 或 header

- **执行**　走普通 Responses 数据面，含本实例 middleware、router、scheduler 和 observer，不嵌套 `host.model`。插件进程仍可经 HTTP 中间件改写请求或用 `host.admin().dispatch` 调用宿主
- **限额**　正文 ≤ 8 MiB，每页最多 4 个并发请求，总期限 10 分钟。响应按单块 pull/ack 传输，每块 ≤ 64 KiB
- **取消**　30 秒未续读、`AbortController.abort()`、`ReadableStream.cancel()`、页面切换、停用或换版均取消。宿主拒绝过期目标，页面不自动切版或重放请求
- **响应**　保留状态、浏览器 `Headers` 可读头及正文字节，不限内容类型。插件按 `response.ok` 判断结果，自行处理模型返回的 409

### 命令行

`PluginBuilder::command_line` 冻结帮助并绑定执行函数。注册及执行用二进制 JSON，控制信封 `{}`。仅退出码为零时，宿主依次独立 CAS 提交待保存账号

模型命令用 `host.keys.list` 展示非秘密 Key，显式选择后查询和执行，无需预绑定

## 数据面入口认证

用 `PluginBuilder::frontend_authentication(identifier, handler)` 同时注册标识和处理器。
仅 `NotMatched` 可按管理员配置继续宿主原生认证。拒绝、异常、身份未映射均拒绝请求

`frontend_auth.identifier` 返回稳定认证器标识。`frontend_auth.authenticate` 接收敏感 Authorization 载荷，返回外部 principal

宿主忽略 `client_key_id` 等附加字段，仅按入口配置映射，再验 Key 启用状态、模型、账号组、并发与预算。不接管管理员登录
