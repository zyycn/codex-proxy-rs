# 独立 Provider

`provider` v1 让一个插件实例拥有自己的平台标识、账号和模型目录。插件定义协议、认证方式和操作，自行执行或选择托管出站。宿主负责分组授权、调度、排队、租约、限流、取消和结算。只替换内置 OpenAI 或 xAI 的上游协议时，使用[受管上游适配器](upstream-adapters.md)

插件运行在[完整信任](manifest.md#完整信任)的独立进程中。有账号的调用会收到所选账号的完整凭据。插件崩溃或退出时，宿主终止受影响的调用并回收资源，其他进程可以继续工作

## 注册平台

在[作者清单](manifest.md#扩展项简写)的 `contributes` 中声明 `"provider": {}`。需要管理页面时另声明 `"management": {"version": 2}`，需要后台对账时另声明 `"maintenance": {}`，并分别注册处理器

`PluginSession::accept` 后，从 `session.handshake().configuration` 读取管理员填写的 `provider_id`。据此构造 `call::provider::ProviderRegistration`，按插件用途选择 `PluginBuilder` 的绑定方式

| 用途 | 绑定方式 |
| --- | --- |
| 仅标准模型 | `builder.provider(registration, execute)?` |
| 仅自定义端点 | `builder.provider_registration(registration)?.provider_endpoints(serve)?` |
| 两者并用 | `builder.provider(registration, execute)?.provider_endpoints(serve)?` |

也可用 `on` 分别绑定 `methods::PROVIDER_REGISTER`、`methods::PROVIDER_EXECUTE` 和 `methods::PROVIDER_SERVE`。`build()` 要求注册处理器和至少一个执行处理器。通过构建器静态声明端点时必须绑定 `provider.serve`，动态返回的声明由插件保证与实际处理器一致

| RPC | 阶段 | 输入和输出 |
| --- | --- | --- |
| `provider.register` | `registration` | 输入 `{}`，返回 `ProviderRegistration` 的 JSON 载荷，最多 64 KiB。仅返回本地声明，避免在启动时访问上游 |
| `provider.execute` | `upstream` | 输入 `TypedCall<ProviderRequest>`，返回 `TypedReply<Empty>` 和标准 `ProviderEvent` 流 |
| `provider.serve` | `upstream` | 输入 `TypedCall<EndpointRequest>`，返回 `TypedReply<Empty>` 和原始响应的 `EndpointEvent` 流 |

以下声明将 `p-team/chat` 映射到上游 `chat-v2`。插件自行执行，模型支持生成和 token 计数

```json
{
  "provider_id": "p-team",
  "display_name": "Team",
  "authentication_kinds": ["team-session"],
  "protocol": "openai",
  "models": [{
    "id": "chat",
    "upstream_model": "chat-v2",
    "account_ids": [],
    "operations": ["generate", "count_tokens"],
    "features": ["tools"],
    "max_output_tokens": 4096,
    "presentation": {},
    "price": { "kind": "tokens", "input_per_million": "0.50", "output_per_million": "2.00" }
  }]
}
```

- `provider_id` 与实例配置一致且全局唯一，含 `p-` 前缀最多 64 字节。后缀非空，只用小写英文字母、数字和连字符，首尾不能是连字符。`display_name` 填 1～128 个字符的展示名
- 仅提供无账号端点时，`authentication_kinds` 可为空。使用账号时至少声明一个自定义认证标识，不能重复。每个标识最多 128 字节。升级时须覆盖已有账号使用的认证方式
- `protocol` 用来匹配客户端请求，最多 64 字节，不能以 `__` 开头。可以自定义协议名，实际请求仍须由对应入口产生。展示名、认证标识和协议均不接受纯空白或控制字符
- `upstream` 可省略。需要托管出站时，在注册对象中加入 `"upstream":{"base_url":"https://api.example.invalid/","transport":"http_sse"}`。配置说明见[执行请求](#执行请求)

### 模型约束

模型数量没有固定上限。目录超出注册回包的 64 KiB 限制时，注册时省略 `models`，再通过[目录发布](#管理账号和目录)提交完整列表。发布请求及结果受 [RPC 帧与会话](../README.md#帧与会话)限制

`id` 是平台内短名，长度 1～191 字节，允许 Unicode 和斜线，不能全为空白或包含控制字符。宿主拼接 `provider_id/id`，例如 `p-team-a/实验室/chat`。短名和 `upstream_model` 各自唯一

需要短名时，通过[运行设置](capabilities.md#公开服务)维护指向限定名的映射。更新本实例目录不会替换全局别名

`account_ids` 必填，只能引用本实例账号且不重复。空数组表示本实例所有满足条件的账号，仍需通过分组授权和运行时资格检查

`operations` 至少声明一个操作。每项是 `OperationId`，以 JSON 字符串传输，长度 1～128 字节，禁止纯空白或控制字符。`OperationId::new("jobs.submit")?` 创建自定义操作，`as_str()` 取原值。标准模型操作使用下表的字符串常量，例如 `OperationId::new(OperationId::GENERATE)?`。`features` 从 `tools`、`vision`、`reasoning`、`json_schema` 选取，无附加特性时填 `[]`。两个数组分别去重。`presentation` 使用 `ModelPresentation`，设置 `max_output_tokens` 时必须大于零

| 操作 | `OperationId` 常量 | 用途 |
| --- | --- | --- |
| `generate` | `GENERATE` | 生成内容 |
| `generate_image` | `GENERATE_IMAGE` | 生成图像 |
| `search` | `SEARCH` | 搜索 |
| `count_tokens` | `COUNT_TOKENS` | 计算 token 数量 |

### 计价

`price` 可省略。`ProviderRequest.price` 或 `EndpointRequest.price` 传递本次价目。端点价目优先于模型价目，按 `kind` 区分两种计价方式

- `tokens` 指定每百万 token 的美元单价，使用十进制字符串。`cached_input_per_million` 省略时按输入价计。插件报告实际用量，由宿主结算
- `plugin` 传入自定义 JSON，例如 `{"kind":"plugin","configuration":{"per_image":"0.01"}}`。插件在完成时填报美元十进制字符串，免费时明确填写 `"0"`。标准模型用 `ProviderEvent::new(completed).report_cost_usd("0")`，端点用 `EndpointEvent::complete().report_cost_usd("0")?`

原生定价页面只管理内置平台。插件通过模型或端点声明价目。已有实际型号的标准档覆盖价优先，倍率由宿主应用。省略价目时插件仍可上报金额，未上报表示未知。要求计价的 Key 须在请求前已有有效价目

### 上报业务数据

调用 `with_provider_data` 将平台自行筛选的业务数据写入请求记录。参数为 JSON 对象，按 UTF-8 紧凑编码后最多 32 KiB，类型或大小不符时返回 `ExecutionEncodingError`。只提交可持久化的业务字段，勿包含凭据、令牌或原始请求正文

- 标准模型在完成事件上调用 `ProviderEvent::new(completed).with_provider_data(data)?`。方法替换 `observation.provider_metadata`，保留其他观测字段。省略 `observation` 时按自行执行的 `plugin` 传输处理。托管出站时，先用注册的传输名设置 `event.observation = Some(gateway_plugin_sdk::call::model::facts::ResponseObservation::new("http_sse"))`
- 自定义端点调用下例中的方法，直接构造 `EndpointEvent::Complete` 时可填 `provider_data: Some(Box::new(data))`。响应头和正文分块不能携带业务数据

宿主将该对象作为请求记录的平台观测，未上报时留空。键或字符串值含 NUL 时宿主忽略这次观测数据，保留已有有效值。业务字段不改变客户端响应、费用、账号绑定或请求身份

## 自定义端点

`ProviderRegistration.endpoints` 声明客户端可以调用的 HTTP 和 WebSocket 路由。标准模型入口和内置接口仍由宿主处理。`models`、`endpoints` 均可省略，默认空列表。以下平台只提供一个统计上传字节数的 HTTP 接口，无需模型或上游账号

```json
{
  "provider_id": "p-team",
  "display_name": "Team",
  "protocol": "team",
  "endpoints": [{
    "method": "POST",
    "path": "/v1/team/size",
    "operation": "team.size",
    "price": { "kind": "plugin", "configuration": {} }
  }]
}
```

每个 `ProviderEndpoint` 的 `method` 是 HTTP 方法，`path` 从 `/` 开始，不含查询串或片段。写入 `/v1/team/jobs/{task}` 时，`{task}` 匹配一个非空路径段，同一模板的参数名不可重复。WebSocket 端点声明 `"method":"GET","websocket":true`

| `model` | 模型来源 |
| --- | --- |
| 省略 | 无模型，`request.upstream_model` 为 `None` |
| `"chat"` | 固定为本实例目录内的短名 `chat` |
| `"$model"` | HTTP 从 JSON 顶层唯一的 `model` 字段读取限定名或显式别名，例如 `p-team/chat`。WebSocket 从握手地址的唯一 `model` 查询参数读取，例如 `?model=p-team%2Fchat` |

使用模型时，当前目录中的目标模型须在 `operations` 中声明端点操作。多实例共用同一方法和路径时，各实例都要使用 `"$model"`，宿主按模型确定唯一目标，拒绝有歧义的匹配

| `account` | 账号选择 |
| --- | --- |
| 省略或 `"none"` | 跳过账号调度，`request.account` 为 `None`。客户端 Key 的鉴权、限流、预算和计费仍生效 |
| `"schedule"` | 宿主按当前授权、模型和账号状态调度账号并获取租约 |
| `{"bound":{"parameter":"task"}}` | 从路径参数 `task` 取得任务 ID，只能使用同一实例、同一客户端 Key 下该任务绑定的原账号，调用时重新检查授权 |

### 任务账号绑定

创建任务的 `POST /v1/team/jobs` 使用 `"schedule"`。客户端拿到任务 ID 后需要立即查询或下载时，用 `with_bound_response` 把小型 HTTP 响应放进唯一的完成事件。下例将任务绑定 24 小时，绑定成功后返回 `201` 和任务 ID

```rust
use std::time::Duration;
use gateway_plugin_sdk::call::{model::ExecutionEncodingError, provider::EndpointEvent};

fn created(task_id: &str) -> Result<EndpointEvent, ExecutionEncodingError> {
    EndpointEvent::complete()
        .bind_account(task_id, Duration::from_hours(24))?
        .report_cost_usd("0.052")?
        .with_bound_response(
            201,
            vec![("content-type".into(), b"text/plain; charset=utf-8".to_vec())],
            task_id.as_bytes().to_vec(),
        )
}
```

先调用 `bind_account`，再附加响应。不要另发 `Head` 或 `Chunk`。宿主确认 RPC 正常结束并写入绑定后，才一起交付状态码、响应头和正文。尾部故障、插件退出或绑定失败时，客户端收不到这份响应。上游已经创建的任务仍由插件管理，已取得的费用按正常规则结算

自定义 RPC 客户端在 `Complete` 元数据中增加 `"bound_response":{"status":201,"headers":[]}`，正文放在同一帧的原始字节段。整个事件含封头、元数据和正文最多 8 MiB。状态码范围为 200～599，204、205、304 不带正文。此方式只支持 HTTP 创建绑定，不能用于 WebSocket 或释放绑定

省略 `bound_response` 时按原有顺序交付各个分块，宿主不缓存整条流。已经发送给客户端的内容无法在绑定失败时撤回

查询和删除端点使用 `{"bound":{"parameter":"task"}}`，例如 `GET /v1/team/jobs/{task}` 和 `DELETE /v1/team/jobs/{task}`。路径参数保留原始百分号编码。例如查询路径为 `/v1/team/jobs/a%2Fb` 时，创建时传给 `bind_account` 的任务 ID 也应为 `"a%2Fb"`。查询时省略绑定操作。确认任务已删除后，可用 `EndpointEvent::complete().release_binding()?` 释放本次调用使用的绑定，释放时不能指定任务 ID 或有效期

`EndpointEvent::Complete.binding` 的类型为 `Option<EndpointBinding>`。每个完成事件最多携带一个操作，宿主确认流正常结束后才提交。自定义 RPC 客户端按下表编码该字段，字符串值无效

| 操作 | 适用端点 | `binding` 的 JSON 值 |
| --- | --- | --- |
| `None` | 全部 | 省略该字段，保留现状 |
| `Some(EndpointBinding::Bind { task_id, ttl_seconds })` | 仅 `schedule` | `{"kind":"bind","task_id":"job-42","ttl_seconds":86400}` |
| `Some(EndpointBinding::Release)` | 仅 `bound` | `{"kind":"release"}` |

- 任务 ID 不能为空、全为空白或含控制字符。插件自行指定有效期，`ttl_seconds` 为 `u64`，范围 1～4,294,967,295 秒。`bind_account` 只接受整秒时长，传入 1.5 秒会报错
- 同一实例和客户端 Key 下，有效绑定只能使用原账号。重复绑定同一账号或查询任务均不续期。到期或释放后，新的 `bound` 调用立即失去该绑定，宿主不会另选账号。插件可重新使用任务 ID 创建绑定
- 绑定有效期间，管理员不能删除对应的客户端 Key。完成任务清理后及时释放绑定，或等待有效期结束。删除原账号或实例会一并清除绑定
- 释放时宿主复核实例是否启用、配置版本与制品是否仍匹配。身份失效时释放失败。身份有效的并发调用取得同一绑定时，重复释放保持幂等，迟到的释放不会删除同一任务 ID 后来创建的绑定

### 收发端点数据

`call.request` 携带 `provider_id`、`operation`、`method`、实际 `path`、模板参数 `parameters`、查询串 `query`、有序字节头 `headers`、`websocket`、`client_key_id`、`upstream_model`、`price` 和 `account`。存在账号时，`EndpointCredential` 提供账号 ID、认证方式、凭据版本及完整凭据。只有声明 `upstream` 且选定了账号的调用才有 `host.upstream()` 托管通道

先处理 `call.payload` 中已读的字节。若 `call.request.streaming` 为真，再按需调用 `call.host.endpoints().read().await?`。下面的 `serve` 配合上面的注册声明使用，边读边计数，响应正文为十进制字节数

```rust
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::provider::{EndpointChunk, EndpointEvent, EndpointRequest},
    client::{Empty, ResponseStream, TypedCall, TypedReply},
};

async fn serve(call: TypedCall<EndpointRequest>) -> Result<TypedReply<Empty>, PluginFault> {
    let mut bytes = call.payload.len() as u64;
    if call.request.streaming {
        while let Some(chunk) = call.host.endpoints().read().await? {
            let EndpointChunk::Data(data) = chunk else {
                return Err(PluginFault::new(ErrorCode::InvalidInput, "仅接受 HTTP 正文"));
            };
            bytes += data.len() as u64;
        }
    }
    let fault = |_| PluginFault::new(ErrorCode::Fault, "端点响应编码失败");
    let body = EndpointEvent::Chunk(EndpointChunk::Data(bytes.to_string().into_bytes()));
    let done = EndpointEvent::complete()
        .report_cost_usd("0").map_err(fault)?
        .with_provider_data(serde_json::json!({"uploaded_bytes": bytes})).map_err(fault)?;
    let events = vec![body.encode().map_err(fault)?, done.encode().map_err(fault)?];
    Ok(TypedReply::new(Empty {}).with_stream(ResponseStream::from_chunks(events)))
}
```

返回 `TypedReply<Empty>`，首结果不带正文，流中每项用 `EndpointEvent::encode()` 编码一个完整事件。长流可用 `ResponseStream::pull` 按需生成

1. `Head { status, headers }` 可省略，若发送必须排在最前且只发一次。HTTP 默认 200，可设为 200～599。WebSocket 省略或填写 101
2. `Chunk(EndpointChunk)` 可发多次。HTTP 使用 `Data(Vec<u8>)`，WebSocket 使用 `Text(String)` 或 `Binary(Vec<u8>)`。收发共用 `EndpointChunk::MAX_BYTES` 的单块净荷限制，较大的 HTTP 正文分块处理
3. `Complete { cost_usd, binding, bound_response, usage, provider_data }` 必须唯一且在最后。按[计价](#计价)上报费用或用量，可选填[任务账号绑定](#任务账号绑定)操作和[业务数据](#上报业务数据)

自定义 RPC 客户端用 `EndpointRequest::encode(body)` 和 `EndpointRequest::decode(bytes)` 处理请求。`host.endpoints.read` 的请求和响应控制对象均为 `{}`，请求载荷为空。响应载荷有字节时用 `EndpointChunk::decode` 解码，编码后的空消息仍是 `Some(chunk)`。仅零字节载荷表示结束，对应 `None`。取消、超时、协议错误或插件退出时，宿主终止受影响的端点调用，不重放请求

## 管理账号和目录

账号表单、授权选择与目录发布放在插件的[管理页面](capabilities.md#管理页面公开入口与-cli)。平台登记后，插件可在处理器中通过 `call.host` 操作，宿主按父调用确定实例。这些回调没有额外的阶段白名单。下表类型均在 `call::provider`

| 入口 | 成功结果 |
| --- | --- |
| `accounts().list_provider_accounts()` | `Vec<ProviderAccount>`，不含凭据 |
| `accounts().save_provider_account(SaveProviderAccount)` | 保存后的 `ProviderAccount` |
| `accounts().delete_provider_account(DeleteProviderAccount)` | `()` |
| `credentials().provider_credential(ProviderCredentialRequest)` | `ProviderCredential` |
| `groups().list_provider_groups()` | `Vec<ProviderGroup>`，含名称、启用状态和关联 Key 数量 |
| `groups().change_provider_groups(ChangeProviderGroups)` | 替换分组后的 `ProviderAccount` |
| `models().provider_models()` | `ProviderCatalog` |
| `models().publish_provider_models(PublishProviderModels)` | 替换后的 `ProviderCatalog` |

1. **创建账号**　使用实例内稳定的 `resource_key`，首字符为小写英文字母或数字，后续可再用 `_.-`，总长不超过 64 字节。设置 `expected_revision: None`，提交账号属性和凭据，保存宿主分配的 `account_id`
2. **授权**　用 `account_id` 和当前账号 `revision` 设置 `expected_revision`，传入管理员选择的全部 `group_ids`。提交空列表撤销该账号所有分组授权。更新或删除也要校验账号版本
3. **维护凭据**　`authentication_kind` 取自注册的认证方式。插件定义 `ProviderCredential.schema_version` 和 `material` 的 JSON 格式。读取时同时提交 `account_id` 和 `credential_revision`。用原资源键和当前账号版本保存更新，省略 `credential` 保留原值。凭据禁止写入清单、页面回显、日志或错误
4. **更新目录**　先读 `provider_models()`，以返回的 `revision` 为 `expected_revision` 完整发布。版本 `0` 表示尚未发布，宿主使用注册目录。正版本的 `models: []` 表示已撤下全部模型。账号和目录版本冲突时，重读后核对差异再决定是否提交

底层 RPC 名由 `call::provider` 常量提供，例如 `SAVE_PROVIDER_ACCOUNT` 对应 `host.accounts.save_provider_account`。参数控制对象为 `{}`，请求与结果的 JSON 放在二进制载荷中。无参请求传 `{}` 载荷，成功删除返回 `null`

## 执行请求

以下为标准模型的 `provider.execute` 合同。自定义 HTTP 或 WebSocket 请求使用[端点处理器](#自定义端点)

`call.request` 包含平台、操作、上游模型、价目、客户端 Key ID、所选账号 ID、认证方式、凭据及其版本、协议、客户端传输、Fast 策略、已耗毫秒和有序请求头。`call.payload` 是原始正文字节。按 `operation` 和 `upstream_model` 编码本次请求，用 `authentication_kind` 和 `credential` 构造上游认证，按 `request_elapsed_ms` 对齐耗时

- **自行执行**　省略 `upstream` 时，插件可用自己的客户端、`call.host.http().send` 或其他普通宿主服务。此时未创建 `call.host.upstream()` 所需的托管通道
- **托管出站**　`ProviderUpstream.base_url` 接受 HTTP(S)，`transport` 选择 `http_json`、`http_sse` 或 `websocket`。可选的 `paths` 按请求路径标记 `inference` 或 `auxiliary` 用途，未列明时按 `inference` 处理。HTTP 用 `call.host.upstream().http(request, body)`，WebSocket 用 `call.host.upstream().websocket(request)`。复用[托管传输接口](upstream-adapters.md#执行与受管出站)，独立平台自行提供认证头
- 成功返回 `TypedReply::new(Empty {}).with_stream(stream)`。使用 `ResponseStream::pull` 按需读取上游，每块由 `ProviderEvent::new(event).encode()` 编码一个完整的 `ExecutionEvent`。同步响应也按标准事件返回。按序报告实际内容、工具、用量与唯一结束，按[计价](#计价)规则填报费用
- 失败如实报告错误和已知发送状态，取消时停止读取并释放资源。是否重试由宿主裁决

自定义协议实现可用 `ProviderRequest::encode(body)` 和 `ProviderRequest::decode(bytes)` 处理执行载荷。重复头的顺序和非 UTF-8 字节会保留。`provider.execute` 的请求与结果控制对象均为 `{}`，首结果不附带正文
