# Codex Proxy RS 接口

[客户端配置](../deploy/README.md#客户端配置) · HTTP、SSE 与 WebSocket 接口索引

| 任务 | 入口 |
| --- | --- |
| 选择凭据与处理响应 | [Client Key 鉴权](#数据面客户端接口) · [管理鉴权](#管理接口) · [错误响应](#管理响应与错误) · [浏览器会话](#统一登录与会话) · [Key 自助页](#key-用量与客户端配置) |
| 选择模型与协议 | [路由与上游支持矩阵](#3-模型数据面与模型目录) · [模型目录](#模型目录) · [Provider 自有操作](#provider-自有操作) · [独立 Provider 端点](#独立-provider-端点) |
| 发送模型请求 | [Responses](#responses-请求与传输) · [Chat Completions](#chat-completions-请求) · [Messages](#messages-请求) · [GenAI](#antigravity-客户端原生生成) · [Images](#images-请求) · [视频直传与读取](#视频直传与读取) · [Sound](#sound-声音生成) · [语音听写](#语音听写) · [Live](#codex-live-语音通话) |
| 处理断线与失败 | [请求 ID 与错误头](#响应标识与错误头) · [WebSocket 与续接](#websocket-与上游传输) · [透传与重试](#透传与错误恢复) · [额度耗尽](#额度耗尽与续写) |
| 管理账号与授权 | [账号](#5-账号) · [导入与 OAuth](#账号能力导入与-oauth) · [代理](#独立代理管理--managed-proxies) · [分组](#6-账号分组) · [Client Key](#7-client-key) |
| 查询额度与用量 | [Key 额度](#api-key-额度查询) · [CPR 互联](#cpr-互联只读协议) · [统计与诊断](#10-dashboard用量与错误) · [费用与服务档位](#费用与服务档位) |
| 调整运行策略 | [运行设置](#8-运行设置) · [并发与排队](#并发与排队) · [智能调度](#智能调度) · [模型定价](#模型定价) · [客户端身份](#provider-客户端身份) |
| 维护实例 | [健康检查](#2-健康检查) · [备份](#9-备份) · [版本与更新](#11-版本更新与重启) · [插件管理](#12-插件管理) |

## 1. 鉴权与公共约定

[HTTP 中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#洋葱中间件)先于路由、认证和正文解析，可改写请求、覆盖本次设置、直接响应或接管 WebSocket 升级。管理、模型、探活及静态资源均适用。下文列宿主默认行为

### 数据面客户端接口

`/v1/*` 和[独立 Provider 端点](#独立-provider-端点)默认使用管理端创建的 Client Key

```http
Authorization: Bearer sk_...
```

仅已保存且启用的 Key 有效。自动生成值以 `sk_` 开头，自定义值原样校验，无固定前缀或长度

| 入口 | 额外支持的认证头 |
| --- | --- |
| `/v1/messages`、`/v1/messages/count_tokens`、`/v1/models`、`/v1/models/{model_id}` | `x-api-key: <Client Key>` |
| GenAI `/v1beta/models*`、`/v1beta:{method}` | `x-goog-api-key: <Client Key>` |

同时提供时优先 `Authorization`。上游密钥来自所选账号

- [入口认证插件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#数据面入口认证)可校验 `Authorization`，宿主按绑定映射外部身份。账号、模型、并发与预算仍由 Key 决定。管理员及 Key 自助登录不受影响
- Codex 原生生图的 `X-OpenAI-Actor-Authorization: proxy-managed` 仅标记托管认证。网关与 OpenAI Provider 均过滤此头，不能替代 Key，勿填真实 token
- 未绑分组可用全部内置账号。独立 Provider 的账号和模型须显式授权。已绑定时，账号须属于至少一个同时允许模型及[请求功能](#分组功能权限)的已启用绑定组。分组可跨 Provider，切换须支持目标模型和操作且可安全重放

#### Codex 客户端版本检查

只检查 OpenAI。Key 鉴权后，专属端点和仅限 OpenAI 的 Key 在入口检查，含新 Responses WebSocket 握手。多平台 Key 的目录只列获准模型，共享入口按原规则选路，Responses WebSocket 逐轮选路。首次、续接或重试选中 OpenAI 时，出站前检查，失败不改道。`/v1/usage`、`/v1/cpr/link` 按各自权限读取

| 设置 | 生效条件 | 拒绝结果 |
| --- | --- | --- |
| `requireCodexClient` | 默认 `false`。开启后拒绝未知客户端，即使未设最低版本 | `403 Forbidden`，OpenAI 为 `codex_client_required`，Messages 为 `permission_error` |
| `minCodexDesktopVersion`、`minCodexCliVersion` | 与开关独立，只检查对应的已识别客户端。`null` 不限制，SemVer 忽略 `+` 后的构建元数据 | 版本缺失、非法或过低均返回不可重试的 `400 Bad Request` |

按 `User-Agent` 产品名或值为 `Codex Desktop` 的 `originator` 识别。单独的 `version` 无效。头部可伪造，不能证明软件来源

- **CLI**　取产品段 Core 版本，忽略括号内应用或 SDK 版本。完整匹配，不区分大小写。支持 `codex_cli_rs`、`codex-cli`、`codex-tui`、`codex_exec`、`codex_vscode`、`codex_sdk_ts`、`codex_python_sdk`、`codex-app-server`、`codex-app-server-sdk`、`codex_mcp_server`
- **共享 App Server 的 TUI**　`Codex Desktop/<Core 版本> … (codex-tui; <TUI 版本>)` 按 CLI 检查前缀。`version` 与 Core 不同或另含 Desktop 应用版本后缀时按 Desktop 检查
- **Desktop**　优先取 `version`。缺失时取 `(Codex Desktop; <应用版本>)`。若头部与 `Codex Desktop/<Core 版本>` 中的有效 Core 版本相同且有应用后缀，也取后缀
- **ChatGPT 远程控制**　完整后缀 `(codex_chatgpt_<平台>_remote; <版本>)` 可识别为 Desktop。平台名非空（如 `android`、`ios`），平台与版本禁含空白、括号和分号。无应用版本时跳过检查，Core 与远程版本均不能证明达标。有头部或应用后缀时照常检查，非法值仍拒绝

Responses 与 Chat 低版本错误示例

```json
{
  "error": {
    "message": "Codex CLI 0.151.0 is outdated. Upgrade to 0.152.0 or later.",
    "type": "invalid_request_error",
    "code": "client_version_too_old",
    "client": "codex_cli",
    "current_version": "0.151.0",
    "min_version": "0.152.0"
  }
}
```

因缺失或非法版本被门禁拒绝时，`code` 为 `client_version_unavailable`，`current_version` 为 `null`，
提示检查客户端版本及反向代理是否保留 `User-Agent` 和 `version` 头

### 管理接口

[管理端 OpenAPI 3.2.1 契约](development.md#管理接口契约)由当前 Rust 源码导出，涵盖管理、登录、Key 自助用量及宿主提供的插件入口。插件透传接口只约定方法、路径和传输格式，具体业务字段由各插件定义。管理端与服务端应同步升级，切换版本后刷新已打开的页面。账号冷却与计费倍率的展示字段已改用结构化数据

`/api/admin/*` 接受身份为 `admin` 的 `cpr_session` Cookie 或 `x-api-key: <admin-api-key>`。非空管理 Key 优先，无效时返回 HTTP 401 和 `/problems/auth/invalid-api-key`，不回退 Cookie

[插件主动分派](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#调用宿主管理接口)由内部路由传入实例身份，写入走系统审计，外部 HTTP 头不能声明

| 项目 | 规则 |
| --- | --- |
| 登录与退出 | 同源 Cookie 始终有 `HttpOnly`、`SameSite=Lax`。仅 HTTP `Origin` 省略 `Secure`，HTTPS、缺失、`null` 或非法来源均保留。忽略 `X-Forwarded-Proto` 等转发头及回源协议。见[公网访问](../deploy/README.md#公网访问) |
| 请求标识 | `x-request-id` 缺失自动生成 UUID，响应头原值回传。设置 `api.request_id_header` 后按该头读取和回传，控制面另以 `x-request-id` 返回同一个值 |
| 缓存 | JSON 和动态响应带 `Cache-Control: no-store`，插件静态资源用私有缓存 |
| 压缩 | 已知长度 ≥ 1 KiB、未编码的非流式 `application/json` 按 `Accept-Encoding` 协商，带 `Vary: accept-encoding`。压缩后带 `Content-Encoding: gzip`。SSE 与模型执行除外 |

配置了 CORS 白名单 origin 时，跨域请求以凭据模式放行，仅允许 `GET`/`POST` 方法和
`authorization`、`content-type`、`x-api-key`、`x-goog-api-key`、`anthropic-version`、`anthropic-beta` 和配置的请求 ID 头。允许的来源可读取控制面的请求 ID 头、`x-request-id`、`Retry-After` 和 `WWW-Authenticate`

#### 管理响应与错误

管理端、登录和 Key 会话接口通过 HTTP 状态区分成功与失败。成功时直接返回 JSON 资源，创建通常返回 201，任务受理返回 202 和任务摘要，无返回值的操作返回 204 空体。批量请求使用[逐项结果](#批量添加测试与删除)。模型协议、插件原始响应和已开始的事件流遵循各自的接口约定。

失败响应使用 [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457.html) 的 `application/problem+json`。示例为账号重置卡仍在处理中的 HTTP 409 响应。

```json
{
  "type": "/problems/account/reset-credit-busy",
  "title": "Credit reset in progress",
  "status": 409
}
```

| 字段 | 约定 |
| --- | --- |
| `type` | 稳定的 URI 路径，用于程序分支和本地化。客户端只识别已知类型 |
| `title` | 固定英文标题。界面按当前语言显示，未知错误使用通用提示 |
| `status` | 与 HTTP 状态一致。嵌入资源中的错误保留该项自己的状态 |
| `params` | 可选的具名公开参数，如 `{ "limit": 200 }`。不含凭据、原始上游响应或内部异常 |
| `outcome` | `"unknown"` 表示操作结果无法确认。先核对状态，禁止自动重放 |
| `errors` | `/problems/validation` 的非空字段错误数组，每项有 JSON Pointer、规则类型和可选参数 |

字段错误的 `pointer` 相对请求根节点，数组从 0 起算。删除第二个 Key 或分组时，ID 无效指向 `/1`。删除第二个账号时，账号 ID 无效指向 `/1/accountId`。以下表单一次返回两个字段问题，HTTP 状态为 422。

```json
{
  "type": "/problems/validation",
  "title": "Validation failed",
  "status": 422,
  "errors": [
    { "pointer": "/name", "type": "/problems/validation/required" },
    {
      "pointer": "/maxConcurrency",
      "type": "/problems/validation/invalid"
    }
  ]
}
```

管理端、登录和 Key 会话的 401 Problem 响应带 `WWW-Authenticate: CPR realm="cpr"`。CPR 是本项目的认证挑战，仍按接口要求使用 Cookie 或管理 Key。只有 `/problems/auth/session-required` 触发会话恢复。逐项操作续期后须由用户重新确认，已接收数据的连接测试不会自动重新开始

未知管理路径返回 404，方法不匹配返回 405 并保留 `Allow`。限流返回 429，有等待时间时读取 `Retry-After` 秒数。排障时保留响应头中的请求 ID。
公开错误的类型、状态和参数见契约中的 `Problem` 和 `FieldViolation` 分支。

手动刷新令牌时，按错误类型处理：

| HTTP 与结果 | 场景 | 调用方处理 |
| --- | --- | --- |
| `409` | 刷新容量、账号租约占用或账号快照冲突 | 按提示等待，或重新查询账号后操作 |
| `400` | 缺少或无效的凭据、已确认刷新令牌失效或账号停用 | 检查凭据或重新授权 |
| `502` | 明确的上游失败，且未归类为凭据永久失效 | 根据错误类型处理上游拒绝、限流或服务异常 |
| `502` 且 `outcome: "unknown"` | 无法确认令牌轮换结果，包括 xAI 返回无效的新凭据 | 先核对账号状态，不要自动重发可能已轮换的一次性令牌 |
| `503` | 刷新服务或依赖暂不可用 | 检查出站连接与依赖服务后重试 |

手动刷新 OpenAI 令牌时，上游 `401` 若明确指出[刷新令牌失效](#openai-codex-oauth-错误)，返回 `400`，其余 `401` 返回 `502`。
两种情况都无需重新登录管理端。
Codex PAT 验证服务不可用和身份响应无效分别返回 `503`、`502` 及对应的安全提示

### 页面时间合同

管理端与 Key 用量接口按 RFC3339 原值排序、比较及提交。`createdAtDisplay`、`updatedAtDisplay`、`expiresAtDisplay` 等仅供显示，按部署 `host.timezone` 生成，通常为 `YYYY-MM-DD HH:mm:ss`。短时、相对时间及图表标签依视图而定，缺失为 `null` 或占位文本

| 场景 | 时间来源与刷新 |
| --- | --- |
| 账号、模型用量和 Key 列表 | 用 `lastUsedAt` 动态显示本地化相对时间，悬停显示 `lastUsedAtFullDisplay` |
| Dashboard | `lastUsedRelative` 相对查询锚点 |
| 账号额度 | `refreshedAtRelative` 相对服务端当前时间，原值 `quota.refreshedAt` |
| 账号冷却 | `rateLimitedUntil` 为截止时间，`quota.rateLimitRecoveryDisplay` 随账号刷新，未冷却时为 `null` |

冷却到期后需要探测时返回 `{ "kind": "waiting_for_probe" }`。剩余秒数按分钟四舍五入后返回 `{ "kind": "remaining", "hours": 0, "minutes": 30 }`，小时非负，分钟为 0 至 59。舍入结果为零时返回 `kind=absolute` 和部署时区的完整截止时间 `value`。界面按当前语言拼接提示

后端相对时间随查询刷新。前端只译分类与单位，勿按浏览器时钟或时区重算

- `null` 显示占位文本，`kind=just_now` 表示不足 60 秒
- `kind=elapsed` 的整数 `value` 向下取整，`unit=minute|hour|day` 在 60 分钟、24 小时处进位，此后用天
- `kind=absolute` 表示按整秒判定的未来时间，`value` 为部署时区完整日期文本

`period=today|7d|30d` 按自然日计算，截止 `asOf`（Unix 毫秒，默认服务端当前时刻）。近 7 / 30 天含当天及前 6 / 29 天。汇总、趋势、列表和分页共用锚点，刷新再更新。日初允许今日快照为空

管理端用量页默认选中今天，日期范围不可清空。仅选中今天时请求部署时区的 `period=today`，其他日期范围按浏览器时区的日界生成显式范围。切换平台或日期时，统计与明细共用一次取时。手动刷新明细仅推进明细锚点，翻页与筛选沿用明细锚点，指标切换沿用统计锚点

显式 `startTime` / `endTime` 须用带偏移的 RFC3339，起点早于终点，遵守接口范围上限。不得混用 `period` 或 `asOf`

图表直接使用后端 `label`、日期提示与空桶。标签省略偏移，可能重名，按原始时间点标识、排序和去重。纯日历日期不转 UTC 午夜

- 日桶按本地日界。小时及 15 分钟桶按 UTC 定位
- 账号请求柱取最近 24 个 UTC 小时桶，含未完当前小时，独立于今日汇总
- 健康时间线按锚点自然日每 15 分钟一桶，夏令时切换日可有 92 或 100 桶

### 管理写入一致性

路由或安全写入在事务内推进 `config_revision`，用于发布及审计。账号、分组返回的 `configRevision` 仅表示提交版本。[运行设置整体更新](#8-运行设置)须带读取版本。代理用 `revision`，插件实例用 `expectedRevision`，各自独立

## 2. 健康检查

| 方法 | 路由 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| `GET` | `/livez` | 无 | 能处理探针即存活，不访问共享存储 |
| `GET` | `/readyz` | 无 | 接流、快照可用且 PostgreSQL 和 Redis 健康。集群另验协调标记，Worker 另验关键任务 |
| `GET` | `/healthz` | 无 | 就绪依赖外加文件日志与关键后台任务 |

成功返回 `204`，就绪或健康检查失败返回 `503`，均无正文。依赖并行探测，共用 2 秒期限。Worker 仅开放这三项

## 3. 模型数据面与模型目录

按客户端协议选择[请求路径](architecture.md#数据面路径命名)。OpenAI SDK 的基础地址以 `/v1` 结尾，调用[语音听写](#语音听写)时 SDK 会追加 `/audio/transcriptions`。通过网关调用 ChatGPT 的 [MCP 工具](#视频直传与读取)时，直接请求 `POST /v1/openai/backend-api/ps/mcp`

除[入站解压保护](#请求解压)外，网关不额外限制 Responses、Chat Completions、Messages、Images 和 standalone Search 的 HTTP 正文长度，也不额外限制 Responses WebSocket 的消息和帧长度。请求字段与协议限制见各入口说明

| 方法 | 路由 | 说明 |
| --- | --- | --- |
| `POST` | `/v1/responses` | [OpenAI Responses](#responses-请求与传输) JSON；`stream=true` 返回 SSE，否则返回完整 JSON |
| `GET` | `/v1/responses` | 通过 HTTP Upgrade 建立 [Responses WebSocket](#websocket-与上游传输) |
| `POST` | `/v1/chat/completions` | [Chat Completions](#chat-completions-请求) 直接转换到所选账号协议；返回单 choice 的 Chat JSON 或 SSE |
| `POST` | `/v1/messages` | [Anthropic Messages](#messages-请求) JSON；`stream=true` 返回 SSE，否则返回完整 JSON |
| `POST` | `/v1/messages/count_tokens` | 返回 Messages 请求的输入 Token 数；见[原生计数与本地估算](#messages-输入计数) |
| `POST` | `/v1/alpha/search` | Codex standalone web search；JSON 请求与响应正文原样转发 |
| `POST` | `/v1/audio/transcriptions` | 上传录音进行[语音听写](#语音听写)，原样返回上游成功响应正文 |
| `POST` | `/v1/openai/backend-api/files` | 创建[视频](#视频直传与读取)或 [Sound 状态文件](#sound-声音生成)并获取上传地址 |
| `POST` | `/v1/openai/backend-api/files/{file_id}/uploaded` | 直传完成后向创建账号确认文件 |
| `POST` | `/v1/openai/backend-api/ps/mcp` | 发现并调用[视频工具](#视频直传与读取)和 [Sound](#sound-声音生成) |
| `POST` | `/v1/images/generations` | 通过 OpenAI Provider 发起[图像生成](#images-请求)，支持 JSON 和 SSE 响应 |
| `POST` | `/v1/images/edits` | 通过 OpenAI Provider 发起[图像编辑](#images-请求)；JSON 原样转发，multipart 上传转为原生 Images JSON |
| `GET` | `/v1/models` | 返回当前 Client Key 可见的模型；OpenAI、Codex 和 Messages 三种响应格式见[模型目录](#模型目录) |
| `GET` | `/v1/models/{model_id}` | 返回当前 Client Key 可见的单个模型，支持 OpenAI 和 Messages 格式 |
| `POST` | `/v1/providers/{provider}/models/{model}/count_tokens` | 调用指定 Provider/model 声明的 Token 计数；请求和响应均为 JSON，计数方式由 Provider 决定 |
| `GET` / `POST` | `/v1/providers/{provider}/http/{endpoint}` | 调用指定 Provider 预先声明的固定 HTTP 操作；不是任意 URL 代理 |
| 按插件声明 | 插件注册的路径 | [独立 Provider 端点](#独立-provider-端点)，支持 HTTP 和 WebSocket |
| `GET` | `/v1/usage` | 查询当前 Client Key 的[日与周额度](#api-key-额度查询)，仅使用网关已结算的 USD 账本 |
| `GET` | `/v1/cpr/link` | 按 [CPR 互联协议](#cpr-互联只读协议)返回当前 Key 获准公开的预算及直连账号池观测 |

OpenAI Provider 的 Codex OAuth 账号使用 Responses 上游，API Key 账号通过 `protocol` 选择 Responses 或 Messages。xAI 使用 Responses，Antigravity 使用 GenAI

| 内置入站协议 | Responses 上游 | Messages 上游 | GenAI 上游 |
| --- | --- | --- | --- |
| Responses | 原生 wire | 不支持 | 不支持 |
| Messages | 不支持 | 原生 wire | 不支持 |
| GenAI | 不支持 | 不支持 | 原生 wire |
| Chat Completions | 直接转换 | 直接转换 | 直接转换 |

选路先匹配入站协议、模型和 Client Key 的账号范围，再由 Provider 确定账号及传输。
原生入口保留上游协议格式。Chat 入口直接转换请求、完整响应和 SSE。插件适配模型须符合绑定的协议、账号及模型范围，见[模型目录](#模型目录)

Responses 和 Messages 按协议中的消息内容和工具结果识别图片输入。工具参数、工具定义中的 JSON Schema 或元数据即使含同名图片字段，也不会单独要求视觉能力。账号配置见[账号能力、导入与 OAuth](#账号能力导入与-oauth)

### Antigravity 客户端原生生成

客户端用 `Authorization: Bearer <Client Key>` 或 `x-goog-api-key: <Client Key>` 访问以下 GenAI 短路径。模型名取自 URL，入口只在当前 Key 的账号范围内选择声明 GenAI 协议的原生模型。Antigravity 支持 OAuth 和 GenAI API Key 账号，目录均与账号凭据版本绑定。OAuth 按账号的项目和迁移开关选择 Cloud Code 或 AICode。API Key 从配置的 API 前缀读取模型，直接发送公开 GenAI 请求。个人账号授权见 [Antigravity OAuth](#antigravity-oauth)

**分组模型**　用基础名配 `generationConfig.thinkingConfig.thinkingLevel` 选档，如 `gemini-4-hydrogen` + `MEDIUM`。普通生成缺档或档位不支持返回 400。显式完整型号及指向完整型号的映射不变

| 目录 | 选档方式 |
| --- | --- |
| Cloud Code | 取 `groupedModels` 的 `thinkingSuffix`，完整型号须在同一目录 |
| AICode | 按可用体验的 `model.modelId` 和 `model.generationConfig.thinkingConfig.thinkingLevel` 分组，目标取体验 `name`，不拼后缀 |

仅选账号目录列出的成员。按最终型号校验账号与分组限制，按对应 `maxOutputTokens` 或 `outputTokenLimit` 检查输出上限。分组随目录刷新，有可访问档位才展示基础名，未声明分组只列完整型号

使用分组名调用 `generateContent` 时，若唯一工具为 `googleSearch` 且未指定 `thinkingConfig`，网关使用所选账号目录中首个可用的搜索型号，Cloud Code 读取 `webSearchModelIds`，AICode 读取 `agySurfaceConfig.webSearchExperiences.experienceNames`，保留搜索选项。同一账号及授权分组须同时允许至少一个具体分组成员和该搜索型号

AGY 在 API Key 模式下使用 `gemini-3.1-flash-lite-preview` 发起同样的独立搜索。网关优先使用显式映射、别名和已有的 GenAI 原生型号。缺少对应型号时，网关使用各 OAuth 账号目录中首个可用的搜索型号，账号和授权分组都必须允许该型号

| 方法 | 路径 | 交付 |
| --- | --- | --- |
| POST | `/v1beta/models/{model}:generateContent` | 原生 JSON |
| POST | `/v1beta/models/{model}:streamGenerateContent?alt=sse` | 原生 SSE，允许最后一个候选结束后继续接收用量帧 |
| POST | `/v1beta/models/{model}:countTokens` | 上游输入计数 JSON，返回 `totalTokens` |
| GET | `/v1beta/models`、`/v1beta/models/{model}` | Gemini 格式的模型列表与详情，见[模型目录](#模型目录) |
| POST | `/v1beta:{method}`（客户端后台指标） | 验证 Key 后返回 `{}`，不启动模型请求 |

流式请求必须提供一个 `alt=sse`。非流式生成和计数可省略 `alt` 或使用 `alt=json`。重复或不匹配的 `alt` 返回 400

OAuth 与 API Key 均直接保留上游 GenAI JSON 和 SSE 数据正文。等待首帧和后续帧时，网关保持静默。首帧前的失败保留 HTTP 错误状态。原生正文保留工具参数、结果和未知字段；OAuth 的思考签名按下述来源规则处理，API Key 不改写签名。客户端归属读取 `User-Agent`、`X-Goog-Api-Client`。网关错误使用 Google RPC 风格的 `error.code`、`error.status` 和 `error.message`。[Google 原生生成协议](https://ai.google.dev/api/generate-content)

上游结构化拒绝保留 HTTP 状态、`ErrorInfo.reason` 和重试时间；HTTP 200 中的 RPC 错误按同一规则处理。已开始交付的原生流通过 SSE 错误帧结束，不重放已输出内容。账号验证链接及其他错误 metadata 仅保留在受控诊断中，不发送给模型客户端

**AGY 请求头**　原生与转换入口均保留未过滤扩展头的原始多值字节

| 场景 | 规则 |
| --- | --- |
| 过滤 | 下游鉴权、Cookie、账号身份（含 `X-Aicode-Account-Track`）、HTTP 传输头、Gateway 的 `X-Goog-Ext-525006001-Bin` |
| OAuth | 按所选账号生成认证和许可证等级，设置 `X-Aicode-Account-Track: consumer` |
| API Key | 仅用所选账号 `x-goog-api-key`，不附 Google 项目 |
| 客户端 | 默认由 OAuth 画像生成 UA，过滤 `X-Goog-Api-Client`。开启[透传](#provider-客户端身份)后两种认证均保留入站 UA 和该头 |
| 计费项目 | `X-Goog-User-Project` 不传给个人 OAuth，不覆盖账号身份。见 [Google 系统参数](https://docs.cloud.google.com/apis/docs/system-parameters) |

OAuth 请求即使开启客户端身份透传，也会过滤以下入站信息

- 反代、浏览器和 SDK 环境头，如 `X-Forwarded-*`、`CF-*`、`Origin`、`Referer` 和 `X-Stainless-*`
- 额外的鉴权与账号标识，包括 `api-key`、`apikey`、`X-Serverless-Authorization`、[Google IAP 身份头](https://docs.cloud.google.com/iap/docs/identity-howto)、`X-Goog-AuthUser` 和 `X-Goog-Quota-User`
- 本地会话头 `X-Http-Session-Id` 和 `X-Session-Id`。网关仍可使用它们绑定账号

以下提示词、工具 ID 和签名处理只适用于个人 OAuth 上游，API Key 保留调用方原生正文。请求头过滤不会清除客户端在系统指令中提供的本地路径或其他工作区上下文

Cloud Code 使用项目、实际型号、`requestType`、`userAgent` 和 `request` 封套，JSON 响应和每个 SSE 帧均取内层 `response`。AICode 直接提交生成正文，`aicode.experience` 使用所选型号，`entitlement.userTier` 使用 `fetchLicenses` 的首个许可证

原生正文在 `systemInstruction.parts` 前添加画像提示词。普通 Chat 转换只发送调用方系统指令及其配置的改写结果。网关移除 `labels` 中 Gateway 添加的 `client`、`goog-originating-logical-product-id`、`goog-originating-service-id`，以及 CLI 的 `inbound_edges`、`fork_source_cascade_id`、`fork_boundary_step_index`。系统指令也接受 `system_instruction`，两者同时提供时以 `systemInstruction` 为准，出站统一使用驼峰名称。其余字段保留原始 JSON 表达与顺序，不经 Chat 或 canonical 请求重建

Claude 原生生成在相邻 `model`／`user` 轮次中补齐缺失的工具 `id`，按工具名配对。同名调用和结果各只有一个时，一侧已有 ID 就沿用，两侧均缺失时生成确定性配对 ID。同名并行调用要求调用与结果数量一致、两侧全部缺失 ID，按各自的出现顺序配对，遵循 [GenAI 并行函数调用规则](https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/tools/function-calling#parallel_function_calling)

生成的 ID 避开正文已有 ID，工具参数、结果、思考签名及已有字段保留原始表达。同名并行历史混有 ID、数量不匹配、孤立结果、ID 冲突或格式错误时保留原样，由上游校验。该兼容只适用于 Claude 原生生成

原生响应的思考签名保持上游原值，不添加网关标记。Claude／Gemini 生成根据已知原生封套识别来源，只移除可识别的异家族签名及对应思考内容，保留普通文本、工具调用和结果。导入 Gemini 的工具历史中，各轮首个工具调用缺少签名时使用官方 `skip_thought_signature_validator` 占位

原生 GenAI 的签名处理不依赖服务端会话缓存。同家族及无法识别的签名保持原样；封套识别不验证签名真伪，也不保证跨账号复用。会话历史中含有无法识别的签名时，切换模型可能遭上游拒绝。此时需新建会话或执行 `/clear`

同账号及归属未知时保留追踪头；会话绑定或本次执行的已有账号归属明确发生切换时，CPR 清理入站或中间件带入的 `traceparent`、`tracestate`、`sentry-trace`、`baggage`。该清理作用于本次出站请求，不修改工具结果、思考签名或业务正文

原生生成依次使用 `X-Http-Session-Id`、`X-Session-Id`、正文 `sessionId`／`session_id` 识别会话，绑定按 Client Key、模型和入站协议隔离。会话识别只用于本地调度，保留客户端正文中的原值

原生 OAuth 生成按 `labels.trajectory_source` 识别 AGY 桌面端（`CORTEX_TRAJECTORY_SOURCE_CASCADE_CLIENT`）和 CLI（`CORTEX_TRAJECTORY_SOURCE_CLI`）的轨迹。网关仅在标签中的 `cascade_id`、`trajectory_id` 和 `last_step_index` 有效时补齐出站标识。独立搜索不补齐，本地账号绑定不变

- Cloud Code 和 AICode 都保留客户端提供的 `sessionId` 或 `session_id`。两者都缺失时，网关从 `cascade_id` 派生 `sessionId`
- 两条通道都保留 `labels.request_id`。仅 Cloud Code 在外层封套中另行生成 `requestId`，其中的步骤号为 `last_step_index` 加一

`countTokens` 接受 `contents` 或完整的 `generateContentRequest`。按账号目录中的方法能力选路，具有 Cloud Code 项目的账号请求 `v1internal:countTokens`，仅发送计数所需的 `request`。API Key 调用公开 GenAI 的 `models/{model}:countTokens`，内部模型与本轮实际选型一致。仅有 AICode 目录的账号不提供计数。网关不做本地估算。计数不生成助手输出，不记为生成用量，仅返回 JSON

生成用量与预先计数独立。JSON 和 SSE 响应中的 `usageMetadata` 仍提供输入、输出、思考及缓存 token；流式正文结束后的用量帧也会被读取。上游未提供的字段保持未知。[账号额度](#antigravity-oauth)取上游返回的剩余比例和重置时间，不用本地 token 累加推算

AICode 生成响应若携带 `creditUsageMetadata.remainingCredits`，会被动更新对应账号的 Google One AI 积分余额；`consumedCredits` 只表示本次消耗，不从旧余额重复扣减。缺失或无效的余额字段不覆盖已有值。积分反馈按账号凭据版本和请求开始时间合并，不刷新 5 小时、周额度快照的时间。生成响应没有对应窗口的剩余比例时，仍通过定时、到期或手动查询刷新窗口进度

Antigravity 模型也可通过 `/v1/chat/completions` 调用，支持 JSON 与 SSE；不接受 Responses 或 Messages 的内置跨协议调用。
Chat 直接映射文本、图片／文档、函数与 custom 工具历史、生成参数和 JSON Schema。未知内容块或无法表达的语义返回请求错误，模型参数的实际支持范围由上游校验。
原生入口保留工具结果；OAuth 的思考签名和系统指令按上述规则处理，API Key 不继承 OAuth 的修补和画像

Chat 多轮请求须携带完整消息历史，工具结果须与调用 ID 配对。通过 Antigravity OAuth 使用 Gemini 普通生成时，各轮使用同一 `X-Http-Session-Id` 或 `X-Session-Id`，网关可为历史中的助手正文及工具调用补回原始思考签名。签名回放要求同一网关进程、Client Key、上游模型、账号凭据版本、资源端点、项目及推理通道，并匹配系统指令和此前消息。记录不可用时沿用普通 Chat 转换，工具历史使用 Google 的 `skip_thought_signature_validator` 标记。缓存读取量取自上游用量

原生 GenAI 按上述来源规则保留真实签名，不以占位值替换同家族签名，见 [Google 签名规则](https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/thinking/thought-signatures)

### Chat Completions 请求

`POST /v1/chat/completions` 必填非空字符串 `model` 和非空数组 `messages`，每轮提交完整历史。按所选账号协议转换，返回 Chat 格式。`stream=true` 返回 SSE，省略、`null` 或 `false` 返回 JSON

Chat 无查询、删除或服务端历史续接接口。Codex OAuth 的上游 WS 支持 JSON 与 SSE [增量续接](#历史匹配与连接续接)，不改变客户端要求

OpenAI SDK 的 `base_url` 指向网关 `/v1`。`CPR_CLIENT_KEY` 用管理端创建的 Key，`CPR_MODEL` 取自该 Key 的 `/v1/models`

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url="https://gateway.example.com/v1",
    api_key=os.environ["CPR_CLIENT_KEY"],
)
completion = client.chat.completions.create(
    model=os.environ["CPR_MODEL"],
    messages=[{"role": "user", "content": "你好"}],
)
print(completion.choices[0].message.content)
```

#### 请求字段

下表列 Responses 映射，Messages 与 GenAI 见表后。模型支持、取值与业务有效性由 Provider 及上游判定。仅结构无法解码或语义无法表达时本地返回 `400`，`param` 指出字段，不回显值

Chat 转为 Responses 时，网关默认通过 `x-codex-exclude: tools,usage.attribution` 和
`x-codex-exclude-stream-fields: delta.sequence_number,reasoning.added.encrypted_content`
请求上游省略转换时用不到的响应字段。调用方显式指定其中任一请求头时，该头沿用调用方的值

| 字段 | 支持与映射 |
| --- | --- |
| `messages[].role` | `system`、`developer`、`user`、`assistant`、`tool`，保持顺序；assistant 文本历史转为 `output_text` |
| `messages[].content` | 字符串或内容块数组。所有角色的 `text`、`input_text`、`output_text` 块均将显式 `"text": null` 按空字符串处理。缺少 `text` 或传入其他非字符串值时返回 `400`。user 和 tool 可包含图片、文件与音频，assistant 支持文本与拒绝内容。tool 返回的字符串若是只含文本块和内联 Base64 图片块的 JSON 数组，且至少有一张图片，按内容块处理 |
| `system`、`developer`、`assistant` 的空正文 | 正文缺省、为 `null` 或 `""` 时省略。数组中移除没有附加信息的空文本块，保留空白字符和带缓存断点的块。数组为空时仍转换 assistant 的工具调用和拒绝内容。全部消息均为空占位时返回 `400` |
| `image_url` 内容块 | HTTP(S) URL 或非空 `data:image/...;base64,...`，保留 `detail`，网关不代取图片 |
| `file` 内容块 | `file.file_id`、`file.file_data`、`file.file_url` 至少提供一种，保留可选 `filename`；URL 和非 PDF 文件为网关的 Responses 扩展，实际支持由上游判断 |
| `input_audio` 内容块 | Chat 的 `data` 和 `format` 转为 Responses `audio_url` data URL；原生音频引用与 `input_text`、`input_image`、`input_file` 内容块也可携带 |
| `messages[].refusal`、assistant 的 `refusal` 内容块 | 保留 assistant 拒绝历史，各角色消息的 `refusal: ""` 按缺省处理 |
| `messages[].tool_calls`、`messages[].tool_call_id` | function 和 custom 调用保留 ID、参数或输入字符串，空调用列表按缺省处理。tool 必须携带正文，显式空 ID 返回 `400`，其他角色忽略空 ID。Responses 按显式 ID 匹配尚未收到结果的调用，允许中间插入其他消息。多个未完成调用共用 ID 时省略歧义结果。ID 缺省或为 `null` 时，具名结果作为独立输出，匿名结果只按紧邻批次的调用顺序配对。需要配对的结果找不到调用时省略，若最终没有输入则返回 `400` |
| `messages[].name`、`messages[].namespace` | Responses 将 tool 消息的非空字符串名称和命名空间随结果携带。Messages 和 GenAI 仍要求调用 ID 并匹配历史，不支持无 ID 的独立输出。其他角色的名称和命名空间作为辅助信息忽略 |
| `tools` | 展开 function/custom 定义，保留 schema 及原生工具对象。custom 的 `format.grammar` 展开为 Responses 的 `format.syntax` 和 `format.definition`。function 的 `parameters: null` 按省略处理，`strict` 省略或为 `null` 时使用 `false` |
| `tool_choice`、`parallel_tool_calls` | 展开指定 function/custom 和 `allowed_tools` 选择；原生选择与并行布尔值交给上游 |
| `web_search_options` | `{}` 即要求上游执行 `web_search`；支持 `search_context_size` 与 `user_location.approximate` |
| `response_format` | 非 `null` 时优先于 `text.format`，保留 JSON Schema；未知格式交给 Responses 上游 |
| `reasoning_effort`、`verbosity` | 非 `null` 时分别覆盖 `reasoning.effort`、`text.verbosity`，取值范围由 Responses 上游决定 |
| `max_completion_tokens`、`max_tokens`、`max_output_tokens` | 映射到 `max_output_tokens`，按本行从左到右的顺序优先 |
| `temperature`、`top_p` | 原值进入 Provider；是否生效见[正文兼容](#正文兼容) |
| `user`、`safety_identifier`、`service_tier`、`prompt_cache_key`、`prompt_cache_retention` | 同语义字段保留原值 |
| `metadata`、`prompt_cache_options`、`moderation` | 同结构对象原样携带，不递归清理业务字段 |
| `instructions`、`reasoning`、`text`、`include`、`max_tool_calls`、`truncation`、`context_management` | Responses 原生扩展，保留原值；`reasoning`、`text` 须为对象 |
| `logprobs`、`top_logprobs` | `logprobs: true` 请求输出文本 logprobs，并携带 `top_logprobs`；返回值位于 Chat 的 `choices[].logprobs` |
| 内容块的 `prompt_cache_breakpoint` | 接受对象，assistant 输出消息不支持。Codex OAuth 在[出站时省略断点](#正文兼容)，Responses API Key 保留原值 |

可选映射参数为 `null` 时按未提供处理。`stop` 的字符串或字符串数组在 Messages 中映射为 `stop_sequences`，在 GenAI 中映射为 `generationConfig.stopSequences`。空数组按省略处理，Responses 忽略此参数。
`seed`、`frequency_penalty`、`presence_penalty`、`logit_bias` 和 `prediction` 没有对应的 Responses 控制语义，接受后忽略，不保证生效。
消息的 `reasoning_content` 和 `reasoning` 作为辅助历史忽略，不转为用户正文

Chat 发往 OpenAI Responses 上游时，超过 64 字符的历史调用 ID 在调用和对应结果中使用同一短 ID。含 `[A-Za-z0-9_-]` 以外字符的工具名在声明、选择和历史中使用同一无冲突别名，JSON 与 SSE 响应还原客户端名称。两种映射均限于当前请求

`n`、`store`、`background`、`modalities` 和 `functions` 可省略或为 `null`。非空值仅接受 `n: 1`、`store: false`、`background: false`、`modalities: ["text"]` 和 `functions: []`。
网关拒绝 `function_call`、`function` 消息角色、音频输出和无法映射的内容类型。
入口不接收 `input`、`previous_response_id` 或 `conversation`；需要服务端续接时使用 `/v1/responses`

未知客户端附加字段在协议包装对象中忽略，不据名称自动转交目标上游；schema、metadata、工具参数和
已识别的原生对象内部不做递归过滤。新工具声明可交给上游，但返回的业务输出仍须具有明确的 Chat 映射

Messages 目标直接生成 `system`、`messages`、`tool_use`／`tool_result` 和 JSON Schema；输出上限采用同一优先级并受所选模型能力约束。
推理设置按所选账号目录决定 adaptive 或手动预算，工具选择与采样参数按 Messages 合同处理。
`service_tier: priority` 映射为 `speed: fast` 并补充目标 beta，`default` 映射为 `standard_only`；不代表两种上游有相同的服务承诺

GenAI 目标直接生成 `systemInstruction`、`contents`、`functionCall`／`functionResponse` 和 `generationConfig`。
两个目标都校验工具调用与结果的配对。函数省略参数定义时使用空对象 schema。custom 工具以单个字符串输入包装成函数，并在 Chat 回程还原。
Messages、GenAI 和 xAI 的 custom 工具只接受未指定格式或 `format.type: text`；grammar 等受约束格式返回 `400`，`param` 指向原始格式字段。
多模态字段按目标能力映射，不支持的内容或声明返回字段错误，不转成另一平台协议重试

#### 响应与共用规则

非流式响应包含一个 `choices` 项，支持文本、拒绝及 function/custom 工具调用；流式响应交付对应的 Chat delta。
两种响应的 `id` 均由网关生成，`model` 保留客户端请求的模型 ID；流内各块使用同一身份。
正常完成的 `finish_reason` 为 `stop`，包含工具调用时为 `tool_calls`；上游明确因输出长度或内容过滤而未完成时，
分别为 `length` 或 `content_filter`

联网搜索使用请求指定的模型，能否搜索取决于上游。搜索请求不接受非空 `tools`，`tool_choice` 可省略或使用 `auto`。
需要由模型在搜索和其他工具之间选择时使用 `/v1/responses`。非流式结果的 URL 引用位于 `choices[0].message.annotations`，
索引对应合并后的消息正文。流式结果保留正文中的行内链接，并在结束前通过 `delta.annotations` 交付结构化引用，
索引对应实际交付的合并正文

`stream_options` 仅在 `stream: true` 时生效，非流式请求也可携带该对象。
流式请求设置 `include_usage: true` 时，网关在完整上游用量可用时于结束前追加 `choices: []` 的用量块，其余块的 `usage` 为 `null`。
未提供完整用量时不补造 Token 数。流式请求支持省略 `include_obfuscation` 或设为 `false`，设为 `true` 时返回 `400`

响应对象的额外普通属性、非必要事件不影响已有内容映射；无法表达的业务输出、缺少必要终态或终态冲突会失败，
不补造成功终态。SSE 已开始后通过 `data: {"error": ...}` 交付错误，再以 `[DONE]` 结束，
因此 `[DONE]` 仅表示流结束，不能单独作为成功依据。
OpenAI 是此入口的兼容目标，混合分组沿用账号范围内的选路与 fallback 规则，
不能据此推导所有 Provider 都具备相同的 Chat 能力

公开的推理摘要和推理文本投影到 `message.reasoning_content` / `delta.reasoning_content`；
推理和上下文压缩的 `encrypted_content` 不作为可读内容返回，密文回放应使用原生 Responses。实际推理用量与上游 Token 明细保留

原生 `image_generation` 工具的图片结果通过网关扩展 `message.images` / `delta.images` 返回，
每项为 `type: "image_url"` 和包含 data URL 的 `image_url` 对象；流中带图片 `index`，预览与最终结果可能更新同一项。
这是 Chat 扩展，需要客户端支持；音频输出和需要客户端执行的其他未映射动作不受支持

Chat 沿用 [Client Key 鉴权](#数据面客户端接口)、[请求期限](#请求期限)、[请求解压](#请求解压)、
[请求头与身份](#请求头与身份)及[隐私策略](#隐私策略)。隐私策略的 `request_body` 面向目标上游正文，
Responses 上游使用 `$.input`，Messages 上游使用 `$.messages`

转换后的请求按选中的 Provider 执行。OpenAI Responses 上游忽略客户端的输出上限，见[正文兼容](#正文兼容)

### Messages 请求

`POST /v1/messages` 接受非空字符串 `model`、非空 `messages` 数组和非负整数 `max_tokens`。
该入口只选择原生 Messages 账号。
消息角色为 `user`、`assistant` 或 `system`，`content` 为字符串或内容块数组；初始系统指令放在顶层 `system`，
会话中的 `system` 消息保留其位置，具体模型支持情况由上游校验。
`stream` 缺省或为 `false` 时返回 JSON，`true` 返回 SSE。每轮须通过 `messages` 发送完整上下文，包括 Claude Code 用 `--resume` 恢复的本地会话。此入口不支持服务端续接或 WebSocket

Messages 生成请求通过 OpenAI Provider 选号时，优先使用 `x-claude-code-session-id` 识别 Claude Code 会话，
缺少有效头部时，从 `metadata.user_id` 的 JSON 字符串读取 `session_id`，或读取字符串的 `_session_<id>` 后缀（此处 ID 只接受十六进制字符与连字符）。
会话标识最长 256 字节，不接受控制字符；普通用户标识和对话内容不用于绑定账号。
同一 Client Key 下的会话沿用[账号亲和与换号](#账号亲和与换号)设置

```bash
curl https://gateway.example.com/v1/messages \
  -H "x-api-key: ${CPR_CLIENT_KEY}" \
  -H 'anthropic-version: 2023-06-01' \
  -H 'Content-Type: application/json' \
  -d '{"model":"<model-id>","max_tokens":128,"messages":[{"role":"user","content":"你好"}]}'
```

Messages 上游保留 `system`、工具、thinking、缓存控制和未知扩展字段，由上游判断具体能力。
流式结果使用 `message_start`、`content_block_start/delta/stop`、`message_delta` 和 `message_stop` 等原生事件，
同协议 SSE 保留原始事件帧；流结束不附加 OpenAI 的 `[DONE]`。`usage` 保留输入、输出及缓存用量，缺失值不补造

Messages 原生字段不经过 Chat 转换器，也不转换为 Responses 或 GenAI。
Messages 上游返回的单个非流式 JSON 正文最多 16 MiB，超限即结束请求；此上限不针对 SSE 全流。
非流式聚合要求工具输入可解析；结构无法解码或缺少必要终态时返回错误

Messages 错误使用 `{"type":"error","error":{"type":"...","message":"..."}}`；SSE 开始后使用 `event: error`。
入口沿用 Client Key 的账号范围、模型权限、并发、预算、取消和[请求解压](#请求解压)保护。
请求中间件处理 Messages 正文，隐私策略的 `request_body` 对应目标上游实际发送的协议结构

Messages 费用按管理员显式配置的模型价格计算，未配置时保留用量并将费用标为未知
当前价格合同未分别表达 fast 加速、1 小时缓存写入和服务端工具单价；请求 fast 或出现这些费用项目时保留用量，费用标为未知

#### Messages 输入计数

`POST /v1/messages/count_tokens` 接受同一格式的 `model`、`messages`、可选 `system` 和 `tools`，不要求 `max_tokens`，
返回 `{"input_tokens":123}`。该接口只计算输入，不生成助手输出；账号范围、模型映射与准入规则沿用模型请求

| 选中的上游 | 计数方式 |
| --- | --- |
| Messages，地址为官方 `https://api.anthropic.com`，HTTPS 端口为 443 | 请求上游 API 前缀下的 `messages/count_tokens`，返回原生计数结果 |
| 自定义 Messages 上游 | 对 Messages 内容使用本地 tokenizer 估算 |
| Codex OAuth | 对 Messages 内容使用本地 tokenizer 估算，仅支持计数，不支持原生 Messages 生成 |

Responses API Key 即使提供同名模型，也不能用于 Messages 输入计数。
本地估算按模型选择 tokenizer，计算可提取的文本、工具定义与工具内容，不包含图片、音频、视频、二进制文档及隐藏推理的模型专用成本。
它不保证与上游账单或完整多模态上下文一致，也不发送上游生成请求或产生上游用量。
官方原生计数失败时保留失败，不静默切换为估算

### Images 请求

Images 原样转发 JSON 请求。调用 `/v1/images/generations` 时，省略 `stream` 或设为 `false` 会返回完整 JSON。
设为 `true` 时，请按响应的 `Content-Type` 读取结果

- `text/event-stream` 按上游发送顺序交付事件。`image_generation.partial_image` 是预览图，`image_generation.completed` 包含最终图片和上游提供的用量。客户端无需等待 `[DONE]`
- `application/json` 表示上游直接返回完整结果，网关原样转发

`partial_images` 可设为 0 到 3，默认 0 表示只请求最终图片。即使请求了预览图，上游也可能直接返回完成事件。流在完成前中断时，请先核对请求记录，重新发起生图可能产生额外费用

`/v1/images/edits` 返回完整 JSON，也接受 `multipart/form-data`，将上传转换为原生 Images JSON 请求

Key 绑定分组后，只从同时允许生图和该图片模型的启用分组中选号。账号自身的模型黑白名单进一步收窄可选范围。
采用严格或优先亲和时优先使用会话主账号。主账号在授权池内但模型权限、套餐或上游协议不支持本次生图时，可以临时借用合格账号，后续聊天仍沿用原绑定

multipart 的 `image` 和 `image[]` 上传按出现顺序组成 `images` 数组，每项为
`{"image_url":"data:image/...;base64,..."}`；`mask` 上传转换为同结构的单个对象。
图片支持 PNG、JPEG、WebP，根据内容识别格式，原始文件字节直接编码，不缩放或重新编码

| 表单字段 | JSON 类型 |
| --- | --- |
| `n`、`output_compression`、`partial_images`、`frame_count`、`frame_duration_ms` | JSON 数字，不经浮点数中转 |
| `stream` | JSON 布尔值 `true` 或 `false`；转换不增加流式响应支持 |
| 其余文本字段，包括未知字段 | 字符串，保留字段名、空白与原值 |

未提供的参数保持缺省；除 `image` / `image[]` 聚合外，其余同名字段按出现顺序保留为重复 JSON 键，
解释与校验交给上游。
缺少图片、损坏的 multipart、无效的 UTF-8 或字段类型返回 `400`。
需要为扩展字段指定其他 JSON 类型，或传入 `file_id` 等图片引用时，使用 JSON 请求

### Provider 自有操作

这两类 `/v1/providers/*` 路由使用同一 Client Key 鉴权、账号组范围、Provider 账号资格、租约、
并发/频率准入、请求记录和发送事实。`provider`、`model` 与 `endpoint` 都是已发布目录中的稳定 ID；
宿主不会接受客户端提供的上游 URL，也不会把下游 Authorization、Cookie、API Key、Host、转发头或
`Connection` 声明的逐跳头交给目标 Provider。原生执行的上游账号认证来自宿主选中的账号

`POST /v1/providers/{provider}/models/{model}/count_tokens` 接受最多 8 MiB 的合法 JSON，且只路由到
为该模型明确声明 `count_tokens` 的 Provider。Core 不解释或重写请求/响应 JSON，响应必须是目标 Provider 按其
声明的计数合同返回的原始 JSON，不从生成 usage 或字符数推算。OpenAI Provider 接受 Messages 的计数正文，
模型由路径指定，账号选择和计数方式与 [Messages 输入计数](#messages-输入计数) 一致。
响应固定使用 `application/json` 并重算 `Content-Length`

`GET|POST /v1/providers/{provider}/http/{endpoint}` 只允许 Provider descriptor 中该 endpoint 声明的
方法；`HEAD`、其他方法、未声明 endpoint 和未声明的方法在出站前拒绝。GET 不能携带正文，POST 正文
最多 8 MiB；query 作为不透明值交给目标 Provider 再按其固定合同校验，不能改变上游 origin 或路径。
成功响应由最多 64 KiB 的有序原始片段组成，聚合后最多 8 MiB，字节不经 JSON 转码。宿主保留允许的
`Content-Type` 和安全业务响应头，移除认证、`Set-Cookie`、`Location`、逐跳、压缩及 framing 头，
并按最终正文重算 `Content-Length`；缺少媒体类型时使用 `application/octet-stream`。Provider 的结构化
失败仍沿用数据面错误映射和已确认的上游状态/可见正文边界，不把非 2xx 成功封套当作成功

Codex 的 review 等子代理请求仍使用 `/v1/responses`，并通过 `x-openai-subagent` 请求头携带子代理类型；
网关不提供独立的子代理请求路径

### 独立 Provider 端点

调用标准模型接口时，用 `GET /v1/models` 查看当前 Key 可用的模型。将完整名称（如 `p-team-a/chat`）或[显式别名](#模型映射)传给该模型支持的接口，例如 `POST /v1/responses`。实例不可用时，限定名不会转给其他平台

调用插件自定义服务时，按插件说明选择 HTTP 方法、路径和传输方式，使用 [Client Key](#数据面客户端接口) 鉴权。宿主优先匹配固定路由。HTTP 与 WebSocket 分开匹配，路径参数占一个非空路径段，保留原始百分号编码。查询参数不参与路径模板匹配

| 端点如何确定模型 | 客户端要求 |
| --- | --- |
| 无模型 | 按插件协议发送正文或消息，无需提供模型名 |
| 固定模型 | 目标由端点指定，客户端传入的 `model` 不改变路由 |
| 按 HTTP 正文分派 | JSON 对象顶层须有且仅有一个字符串 `model`，填写限定名或显式别名 |
| 按 WebSocket 握手分派 | 在握手 URL 中提供一个 `model` 查询参数，填写 URL 编码的限定名或显式别名，如 `?model=p-team-a%2Fchat` |

多个实例共享同一入口时，模型决定目标平台。例如，启用 Provider 示例并发布 `p-team-a/chat` 后，用获授权的 Key 向 `POST /v1/sample/inspect` 提交 `{"model":"p-team-a/chat"}`，可查看选中的平台和上游型号

**授权与任务归属**

- 所有端点都受 [Key 并发、频率与预算](#限额与调度)约束。有金额限额的 Key 需要[可用价目](#费用与服务档位)
- 指定模型时，模型须支持该操作。即使执行时不使用账号，Key 也须获准访问支持该操作的来源账号和实际型号
- 无模型但需要账号时，账号和至少一个包含它的启用绑定组均须允许全部模型。无模型且无需账号时，不要求账号分组授权
- 创建端点可选择[绑定成功后交付](../backend/crates/gateway-plugin/sdk/docs/providers.md#任务账号绑定)。此时客户端收到任务 ID 就可以查询，绑定失败时不会收到插件准备的成功响应。普通流式端点仍逐块交付
- 查询或下载绑定账号的任务时，沿用创建任务的实例和 Client Key，将任务 ID 填入插件指定的路径段。宿主重新检查原账号的权限和可用性。查询不会续期，绑定过期或释放后无法继续读取，宿主不会切换账号重试

**传输与错误处理**

- HTTP 按原始字节传递正文，过滤客户端认证头、Cookie 和逐跳头。上传受[请求解压上限](#请求解压上限)约束，预先发现超限时返回 `413`
- 按正文分派时，宿主先完整读取并按编码解压检查。缺少、重复或非字符串的 `model` 返回 `400 invalid_model`。其余上传按需读取，中途超限时插件可能已收到部分数据
- HTTP 响应支持流式原始字节。业务状态码由插件指定，默认为 200。宿主保留 `Content-Type`、`Content-Encoding` 及允许的业务头，过滤 `Set-Cookie` 等敏感头和逐跳头。已开始交付时发生故障，响应流可能提前中断
- WebSocket 在握手时鉴权并选定目标。按握手分派时，解码后缺少、重复或全为空白的 `model` 返回 `400 invalid_model`，找不到目标模型时返回 `404`。插件收到原始查询串
- 一条 WebSocket 连接对应一次请求。按插件协议收发文本或二进制消息，保留消息边界，每条消息的载荷上限为 8 MiB 减 64 字节

宿主不会自动重放自定义端点请求。连接中断、超时或响应不完整时，操作可能已经生效，已收到的费用仍参与结算。再次提交创建任务等写入请求前，先按插件提供的查询方式确认结果

### Responses 请求与传输

[请求期限](#请求期限) · [请求头与身份](#请求头与身份) · [正文兼容](#正文兼容) · [WebSocket](#websocket-与上游传输) · [传输选择](#上游传输选择) · [消息大小与回退](#消息大小与回退) · [重试边界](#流式交付与重试边界)

#### 请求期限

默认不限模型执行总时长。[排队](#并发与排队)、连接、空闲及心跳独立计时。[插件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型请求与-attempt)可从请求开始限制本次总时长

| OpenAI Responses HTTP/SSE 阶段 | 每次尝试的期限 |
| --- | --- |
| 连接、上传、等待响应头及读取错误正文 | 自发送起共 300 秒，连接最多 15 秒。错误正文超时保留状态码和请求 ID，不返回残缺正文，不据此重放 |
| 成功响应正文 | 响应头后 300 秒内须收到首块，每块重置计时 |

`api.request_timeout_seconds` 默认 `null`，只限 HTTP 路由返回响应前的等待，不限已返回的流或 WebSocket 每轮执行。断连或取消终止对应执行，反代和客户端可另设期限

#### 请求解压

`POST /v1/responses`、`POST /v1/chat/completions`、`POST /v1/messages` 和 `/v1/messages/count_tokens` 先鉴权，后按 `Content-Encoding` 解压并解析 JSON。Responses 读正文前验 Key，zstd 可边收边解压，收齐且 JSON 合法才执行

| 输入 | 处理 |
| --- | --- |
| 未指定、空值或 `identity` | 使用原文，不查解压上限。WebSocket 文本帧也不走此路径 |
| 单一 `gzip`、`deflate`（zlib 封装）或 `zstd` | gzip 多成员及 zstd 多帧连续解码，合计受 `responsesMaxDecompressedBodyBytes` 限制。zstd 回溯窗独立限 64 MiB，超出按解码失败处理 |
| 展开将超限 | 停止解压，返回 `400 request_too_large` 及上限字节数 |
| 编码不支持、逗号叠加或重复 `Content-Encoding` 头 | `400 unsupported_content_encoding` |
| 压缩损坏、截断或 JSON 非法 | `400 invalid_json` |

Messages 使用 `invalid_request_error` 封套。本地错误不含正文及解压库细节。[上限及插件出站范围](#请求解压上限)独立于模型上下文与 Token 限制

#### 请求头与身份

Responses HTTP 与 WebSocket 共用以下规则。API Key 与 OAuth 共用[客户端身份](#provider-客户端身份)（`User-Agent`、`originator`、`version`）。原始头仍供 CORS、鉴权和本地观测使用

| 类别 | 出站规则 |
| --- | --- |
| 链路 | 过滤逐跳头、反代元数据（`cf-*`、`x-forwarded-*`、`forwarded`、`via`、`cdn-loop`）、`Accept-Encoding` 和 `Content-Encoding`。不影响响应 `cf-ray` 等诊断头 |
| 压缩 | HTTP 声明 `Accept-Encoding: zstd,gzip`，流式解压响应。WebSocket 独立协商帧压缩 |
| 下游环境 | 一律过滤 `x-stainless-*`、`Origin`、`Referer`、`sec-ch-ua*`、`sec-fetch-*`，与 User-Agent 无关 |
| 认证 | 仅用所选账号。API Key 不带 OAuth Cookie、ChatGPT 账号身份或下游 `X-OpenAI-Actor-Authorization` |
| 业务 | 透传 `thread-id`、turn metadata、Lite 及未知扩展，无固定白名单。`session_id` 头仅为入站别名，`session-id` 优先且用于出站。不影响正文 `client_metadata.session_id` 和 `prompt_cache_key` |
| 排除字段 | 只转发客户端提供的 `x-codex-exclude`（响应字段）和 `x-codex-exclude-stream-fields`（流事件字段）。WS 握手读取两组值，均匹配才复用。变化时精确续接须重放完整历史 |
| 驻留与路由 | [`openaiRequestSettings`](#数据驻留与路由) 覆盖 `x-openai-internal-codex-residency` 和 `x-openai-account-routing-override` |

**安装身份**　过滤下游 `x-codex-installation-id`。有种子时按种子、Key ID 与账号 ID 稳定派生，否则取账号持久值。正文 `client_metadata["x-codex-installation-id"]` 与 turn metadata 已有安装 ID 共用该值

- 所有 Core 画像向配置上游发送已认证的普通 Responses 时，HTTP 与 WS 握手均带同值安装头
- Guardian classifier、housekeeper 只改已有正文安装字段。Images、Search、视频、Sound、听写、Live、目录及账号接口不主动加头。桌面 `oai-did` 见[账号辅助请求](#codex-账号辅助请求)

**换号清理**　明确换号时，仅在本次出站移除 `traceparent`、`tracestate`、`sentry-trace`、`baggage`、`x-openai-fedramp`。同步清理正文、`client_metadata`、turn metadata 同名字段、`ws_request_header_*` 副本及 `ws_request_header_oai_client_session`。同账号或归属未知保留原值，业务输入及工具结果不变

**FedRAMP**　默认透传原始多值，换号按上文清理。以下任一条件成立时模型请求只发一个 `x-openai-fedramp: true`

- OpenAI OAuth 令牌声明 FedRAMP，或 PAT 经 `whoami` 确认
- Responses API Key 以 `sk-proj-fedramp-` 或 `sk-svcacct-fedramp-` 开头。区分大小写，不改变上游地址，不适用于 Messages

同账号换令牌导致声明变化时新建上游 WS，旧连接精确续接须客户端重放。[受信插件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型请求与-attempt)可显式覆盖账号与画像默认头，不按认证或会话字段名拦截

##### 会话标识与请求隔离

Responses、Images 与 Search 按[隔离范围](#关联标识隔离范围)稳定派生会话、线程和父子引用，无需映射表。范围不变时，安装种子、画像、凭据刷新及重启不影响映射。无 Key 的后台请求按账号安装身份映射

| 标识 | 规则 |
| --- | --- |
| UUIDv7 | 保留毫秒时间戳与版本，只改随机部分。其他格式按完整值派生 64 位十六进制串，不生成 v4 或补造时间 |
| 线程 | `prediction_source_thread_id` 与 `forked_from_thread_id` 同指一线程时共用映射 |
| 窗口 | 官方格式保留 `{映射后的 thread_id}:{原窗口序号}`，其他格式按普通标识映射。`context_window_id` 独立处理 |
| 请求 | `x-client-request-id` 复用会话或线程 ID 时同值派生，缺失时映射网关请求 ID |
| Search | 只替换会话 `id` 的原始字节，其余正文不动 |
| 缓存 | `prompt_cache_key` 独立映射完整键，缺失不补。同原值同结果，同账号显式共享仍有效。普通对话默认取会话 ID。换号不保证命中，以返回用量为准 |
| 内部任务 | 缓存键引用 UUIDv7 且匹配任务身份及来源线程时，保留 `guardian:`、`guardian-v2:` 或 `memory_consolidation:` 前缀，映射同一线程 UUID |

换号首单即映射 `session_id`、`thread_id`、窗口及对应头。请求头、正文、`client_metadata`、turn metadata、已识别 WS 副本和 Desktop 自动 Git 上下文共用映射。[换号清理](#请求头与身份)不转移原账号路由 token、原生 response ID、连接或账号状态

以下原值不变

- 输入项元数据（含 `internal_chat_message_metadata_passthrough.turn_id`）、`turn_id`、`parent_turn_id`、`root_turn_id`、`prediction_source_turn_id`
- `x-client-turn-id`、Images `x-codex-image-turn-id`、Desktop 自动 Git 上下文 `clientUserMessageId`
- 续接 response ID、历史 item/call ID、业务正文和未知扩展

受信插件可读原始请求，在 [`outbound`](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#上游出站准备) 自行生成身份并改写完整请求。宿主不重新派生或补回业务字段，选号与计费归属不变

**轮次元数据**　`x-codex-turn-metadata` 头与 `client_metadata` 同名字段分别转发。安装身份按账号生成，会话按上表映射。WS 握手头仅首轮使用，后续帧在正文携带。对话和压缩优先按当前帧识别。`x-codex-beta-features`、`x-responsesapi-include-timing-metrics` 原样透传

**路由 token**　同轮原样回传上游签发的 `x-codex-turn-state`，新轮省略，换号清除。WS 仅首轮取客户端握手值，当前帧优先。Codex OAuth 写入本轮 `response.create` 的 `client_metadata`，上游新握手省略此头。续接及账号状态独立验归属

#### 正文兼容

Codex OAuth 与 Responses API Key 的生成请求共用以下规则，覆盖 HTTP/SSE 和 WebSocket

| 顶层字段 | 处理 |
| --- | --- |
| `max_output_tokens`、`max_completion_tokens`、`max_tokens` | 移除，**输出可能超过指定上限** |
| `temperature`、`prompt_cache_retention` | Codex 不接受，移除 |
| `store` | 仅缺失时补 `false` |
| 字符串 `input` | 展开为单条 `user` 消息数组，条目为 `{"type": "message", "role": "user", "content": [{"type": "input_text", ...}]}` |
| 数组 `input` | 仅显式 `type: "message"` 且 `role: "system"` 时改为 `developer`。保留内容、顺序及其他字段。其他输入类型透传 |
| `prompt_cache_key` | 不用于补造会话或线程头，缺失身份保持缺省 |

保留 `instructions`、`reasoning`、`include` 及未知字段。顶层过滤不触及工具参数 schema、输入内容和 `client_metadata` 内同名字段

顶层和 `input` 中每条 `configuration_update` 的 `reasoning.effort` 显式为 `"none"` 时，仅当所选账号的上游模型目录列出 `low` 且未列出 `none` 时，网关才将该值改为 `"low"`。其他情况保留原值

发往 Codex/OAuth 的 Responses 请求另按下表处理；API Key 上游保留这些字段。规则只匹配表中列出的位置

| 请求字段 | Codex/OAuth 出站行为 |
| --- | --- |
| `top_p`、`frequency_penalty`、`presence_penalty`、`chat_template_kwargs`、`user`、`metadata`、`safety_identifier` | 省略；采样参数取默认值时也省略 |
| `stream_options.include_usage` | 省略该成员，保留其他流式选项 |
| `truncation`、`stop_sequences`、`prompt_cache_options` | 分别仅在值为 `"disabled"`、`[]`、`{}` 时省略；显式策略交给上游校验 |
| `input[].prompt_cache_breakpoint`、`input[].content[].prompt_cache_breakpoint`、`input[].output[].prompt_cache_breakpoint` | HTTP 和 WebSocket 均省略这些缓存断点。工具参数、工具定义和更深层业务数据中的同名字段保持原样 |
| 搜索工具声明与 `tool_choice` | `web_search_preview`、`web_search_preview_2025_03_11` 映射为 `web_search`，保留搜索选项；同样适用于 `additional_tools`、`tool_search_output` 和 `allowed_tools` 中的声明 |
| `access_programs` | 正式生成请求未携带此字段，且选中 OAuth 账号的目标模型目录中 `available_access_programs.cyber` 包含 `standard` 时，补入 `{"cyber":"standard"}`；预热、目录未知或未声明支持时不补，显式字段（含 `null`）原样保留 |

Cyber 默认值在选号后按实际上游模型解析，不使用其他账号或客户端别名的能力。此行为对齐 Codex 未开启 Daybreak 时的 OAuth 默认请求，无需额外客户端设置；API Key 上游不补入，网关不会自动选择 `daybreak_blue` 或 `daybreak_red`

显式指定 `access_programs.cyber` 为 `daybreak_blue` 或 `daybreak_red` 时，HTTP 和 WebSocket 只选择在映射后的上游模型上声明对应档位的 OpenAI 账号。选号、排队重查和重试均使用[账号目录缓存](#模型目录查询与导出)。目录未知、只有普通模型 ID 或只声明另一档的账号不能承接请求。无匹配账号时请求失败，不降档或转发给其他平台

选定 Codex/OAuth 上游后，HTTP 和 WebSocket 按相同规则处理 `input` 中的回放条目，适用于所有 User-Agent。API Key 上游保留这些历史字段

- 显式 `message` 带有普通消息角色和完整文本正文（非空字符串或仅含 `input_text`、`output_text` 的非空数组），且未携带顶层 `encrypted_content` 时，省略未被本次请求的 `item_reference` 引用的 `item_…` ID。消息正文和顺序保持不变
- 显式 `reasoning` 移除顶层 `status`。该项具有非空字符串 `encrypted_content` 时，还会移除非空数组 `content`。缺少非空加密载荷的明文历史由上游判定
- 仅在明确换账号的本次请求中，出站省略带有非空 `encrypted_content` 且未被输入引用的 `reasoning` 项。保留明文推理、压缩项、工具调用及其他类型的密文。后续同账号请求即使仍属同一轮，也不再按换号过滤

过滤请求头无法匿名化客户端。系统提示词、工具定义、工具结果、工作目录及其他业务 metadata 仍可能包含客户端环境信息。
环境正文中的工作区路径、shell 和文件权限信息不会因位置覆盖而隐藏。
turn metadata 中的 `workspaces` 可能包含仓库绝对路径、Git 远端地址、提交及工作区变更状态。这些字段的处理取决于已启用的[隐私策略](#隐私策略)

##### Guardian 审核请求

Codex 客户端按本地登录方式和模型卡选择同步 Guardian 审核模型。使用默认模型卡时，
API Key 登录通常选择 `gpt-5.6-luna`，ChatGPT 登录选择 `codex-auto-review`。
“系统设置 → 平台设置 → OpenAI → 自动审批”中的“专用审核模型”默认开启。关闭后沿用客户端模型。开启时，网关按当前请求的
Guardian 身份识别同步审核和审核预热，优先选择允许 `codex-auto-review` 的原生 OAuth 账号。
入站审核模型可以是任意名称。普通请求、后台分类和会话整理沿用原模型。
缺少合格账号时，网关按客户端模型正常选路。严格会话亲和下，如果父账号不在专用模型候选中，子审核沿用客户端模型并跟随父账号。
管理员显式模型映射、别名与已绑定的适配器和中间件优先。
已有续接沿用绑定账号及已记录的审核模型；无法确认模型兼容性时要求客户端重放。执行开始后的重试保持已选模型

发往 Codex OAuth 的同步 `codex-auto-review` 审核带 `x-codex-guardian: reviewer`，
后台分类带 `x-codex-guardian: classifier`。这两类请求都省略顶层 `service_tier` 和
`x-codex-routing-hint`，分组强制加速同样适用。后台会话整理保留会话层级并省略上述两个请求头。
后台分类和会话整理的 HTTP 请求使用未压缩 JSON。普通 OAuth 生成和同步审核的 HTTP 正文使用 zstd。
中间件设置的角色头优先于客户端。同一来源的角色头取值冲突时保留原始多值，网关按普通请求选择传输和压缩方式

同步审核和后台分类的 `client_metadata.parent_response_id` 只有在网关记录能确认同一 Client Key、
同一 OAuth 账号的父响应时才发送，HTTP 和 WS 收到的父响应都可验证。预热请求可以没有父响应。
同步审核可复用该父响应有效的上游 WS 路由 Cookie。缺少可用 Cookie 时仍可发送已验证的父响应 ID；
父响应记录淘汰或网关重启后，网关省略该 ID 并继续审核。
网关保留父会话发来的 `guardian_credits_requested`，不会根据账号类型补造该字段，已识别的
Guardian 子请求会移除它。序列化 turn metadata 内普通扩展的同名字段保持原样

#### WebSocket 与上游传输

公开 HTTP 请求在路由匹配前经过已绑定且匹配入口路径的 `http` 中间件。插件可以改写握手路径和请求参数。
已升级的 Responses 连接在入站解析前和出站写入前经过 `websocket` 中间件，完整消息与主动发送接口见
[SDK 洋葱中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#洋葱中间件)。下述规则描述默认协议处理

Responses WebSocket 接受文本消息，`response.create` 在同一连接串行执行。当前响应期间收到的后续创建请求
留在有界接收队列中，待当前响应完成终结和写出后再逐条校验、准入与执行，不因请求提前到达而断开。
接收队列容量为 32 个事件，超载仍关闭连接；Ping/Pong、客户端关闭和服务关闭不等待队列中的请求执行

原生上游 WS 帧里的 `x-codex-ws-stream-request-start-ms` 在连接可用后、发送前写入。
如果出站插件接管了帧正文，网关按插件返回的字节发送，保留其签名和时间戳

网关分别维护两段链路的心跳：上游 WS 定时发送 Ping 保活并回复 Pong，下游 WS 独立探活；Ping/Pong 不跨段转发，也不转换为 SSE 事件。
下游探活包含消息接收中的字节进度，完整消息收齐后才进入中间件与请求处理。
客户端断开时取消当前执行，并释放仍归该客户端所有的上游连接。`response.completed` 结束本轮响应

| 入站 → 上游 | 正常回答结束后的连接处理 |
| --- | --- |
| SSE → SSE | 结束本次响应流，底层 HTTP 连接由 HTTP 连接池管理 |
| SSE → WS | 结束 SSE，上游 WS 归池，按无客户端绑定的空闲期限回收 |
| WS → SSE | 通常保留下游 WS。需要完整重放的 OpenAI 大包回退按下述规则重连 |
| WS → WS | 保留当前绑定的上游 WS，支持下一轮续接 |

##### 历史匹配与连接续接

Codex OAuth 的 Responses SSE 和 Chat Completions（JSON、SSE）在 `store=false` 且复用同一上游 WS 时可增量续接。显式续接和出站插件接管的帧沿用各自合同

1. **匹配**　先执行隐私规则，再按 Client Key、入口协议、模型、工具、推理等配置匹配。轮次头用改写后的握手值
2. **指纹**　未压缩或 zstd 分块 Responses 可提前计算长字符串摘要。逐字节核对上传内容，字段改写、转义解码或未命中则按最终值重算。索引仅本次本地使用，不调用模型
3. **换号**　首单先算完整历史指纹，再从出站输入移除未引用的旧加密推理，后续仍可匹配原前缀。会话及 Desktop 自动 Git 上下文按[隔离范围](#关联标识隔离范围)映射
4. **发送**　前缀匹配上轮已完成的输入和输出时发 `previous_response_id` 及剩余输入（可空），随附本轮元数据与额外属性。换连接或不匹配则发完整输入

对 `/v1/responses` 的 HTTP 流式请求，若上游 WS 以 400 `unsupported_persisted_item_context`
拒绝网关自动补入的 `previous_response_id`，且 `error.param` 指向该字段，
网关会在[允许重试](#流式交付与重试边界)时用原账号重发一次本轮完整输入。
重发优先使用新 WS，发送前仍可按原有规则回退到 HTTP。客户端显式传入的 `previous_response_id` 不触发这项恢复

具备上述增量续接条件、携带非空完整历史的 HTTP 请求优先复用空闲 WS，多个候选时优先选择历史前缀匹配最长的连接。
同一实例上同一连接池键的连接都在使用时，按需扩至最多三条，共用原有建连和出站代理限额。
分支占满或额外连接拿不到代理名额时，最多等待一个 [`fastPathBudgetMs`](#openai-websocket-连接池) 周期。到期仍无可用连接时，允许回退的请求走 HTTP 并发送完整输入。
分支选择只用于挑选连接。取得连接后仍按该连接的历史校验增量续接条件，显式 `previous_response_id` 不参与分支选择。
上游是否命中缓存及实际用量以当轮响应为准

Chat 仅在上一轮输出为一条纯文本助手消息或一次普通函数调用时尝试续接。
历史消息中的缓存断点仍参与本地比较，改动旧断点会发送完整输入。新增消息的断点不影响已有前缀匹配。
消息正文须一致，函数调用须匹配调用 ID、名称和原始参数。输出中包含推理项、拒答、多项输出或无法回填的内容时，下一轮发送完整输入。
连接内的历史匹配只保留响应 ID、项数和摘要。实际用量以当轮上游返回为准

下游 SSE 或新 WS 用最近的响应 ID 接手原上游 WS 后，旧下游 WS 失去控制权，空闲时可能收到关闭码 1000。
切回 WS 时可新建下游连接，使用接手后最近一轮的响应 ID。能否续接取决于原上游 WS 是否仍持有该响应

活跃客户端 WS 的绑定不受普通空闲回收期限约束；上游 Close（不限关闭码）、EOF、传输读写失败、总寿命到期或连接被回收仍可能使连接内续接失效，
网关在收到绑定上游的失效通知且下游空闲时，以关闭码 1000 要求客户端重连并发送完整输入。
终态后的结算先完成，已接收或正在处理的客户端消息先按原合同执行；启用 WS 帧中间件时保留连接。
续接请求与失效通知同时到达时，仍按 `previous_response_not_found` 合同完整重放。
具体心跳和回收参数见[部署与运维](../deploy/README.md#公网访问)

Codex OAuth 上游 WS 首包未声明搜索时，后续新增 `web_search` 声明需要新连接，非生成预热也属于首包。
HTTP/SSE 与 WS 入站共用此判断；新链在发送前重新建连，依赖原连接的增量请求返回
`400 previous_response_not_found`，由客户端携带完整历史重试。网关保留请求中的搜索配置；
已初始化搜索的连接可以继续复用，临时移除搜索或从文本搜索增加图片搜索不触发此回收。

##### 消息转发与中断

除 `response.create` 外的文本消息默认发送到当前执行绑定的上游 WebSocket，未知类型、模式和扩展字段由上游校验。
控制消息不重新选号、不创建推理 attempt。响应结束后原连接仍可接收控制消息并返回上游事件，下一轮使用新绑定

新一轮复用同一条上游连接时，若 `response.interrupt.accepted` 或 `response.interrupt.failed` 的
`response_id` 与该连接上一轮终态的非空响应 ID 一致，网关会忽略这条迟到的回执，保留本轮原有的重放条件。
本轮回执、无法确认归属的回执和未知事件仍按原顺序转发

生成期间，`response.interrupt` 的 `discard_partial_items` 模式若指向当前逻辑请求已交付的响应 ID，
网关根据本轮上游处理。重试交付新的 `response.created` 后，尚未明确拒绝的中断按新连接的策略处理，转发时使用新 ID

- OpenAI API Key 连接官方 `api.openai.com/v1/responses` 时，网关在发送前拒绝该中断，所有模型适用。
  这可避免上游因 `unsupported_native_inflight_message` 关闭连接。Codex OAuth 和第三方地址仍转发中断
- 没有绑定上游控制通道时（包括实际走 HTTP），网关也会拒绝有效的中断请求。未知控制消息、未知模式或无效响应 ID 字段仍返回 `400`

网关拒绝中断时返回带原 `response_id` 的 `response.interrupt.failed`，当前响应继续交付真实事件与终态。
客户端可收完后再续接。该事件不表示上游已停止生成或丢弃部分输出。
除上述重试期间保留中断的情况外，已绑定的原连接失效或发送失败仍返回 `400`，不能通过控制消息新建上游连接。
跨账号缺少原连接上下文时，仍通过恢复错误要求客户端完整重放

中断后继续转发上游事件与终态；只有 `response.incomplete` 的 `incomplete_details.reason` 为
`interrupted` 时，才按官方中断语义保留原连接续接能力。部分输出是否被丢弃以上游终态为准。
控制帧发送成功不等于上游已确认中断；若上游仍返回 `response.completed`，按正常完成处理

##### 上游传输选择

`supports_websockets` 只控制客户端到网关。上游传输在账号编辑页设置

| 账号 | 默认 | 可切换 |
| --- | --- | --- |
| Codex OAuth | WS（`prefer_websocket`），即使客户端用 HTTP/SSE | SSE（`http`） |
| Responses API Key | HTTP/SSE | `prefer_websocket` |
| Messages API Key | `http` | 无 |

- **必须 WS**　协议预热、依赖 WS 的非持久化新链及连接内续接
- **压缩**　按 turn metadata 的 `request_kind: compaction` 或输入 `compaction_trigger` 识别。HTTP 入站未指定 `use_websocket: true` 且不依赖 WS 时保留 HTTP/SSE。WS 入站沿用常规策略
- **无可用 WS 账号**　若授权内仍有状态正常的 HTTP/SSE 账号仅因传输被排除，返回 `503 websocket_account_unavailable`。兼容账号若已耗尽额度则同时提示。可改账号上游为 WS 或客户端为 HTTP/SSE
- **提前关闭**　终态前收到上游 Close 1000 仍算失败

同一 Client Key 和线程的 WS 传输失败耗尽重试预算后，允许回退的请求暂用 HTTP/SSE。
冷却从降级时开始，持续 5 分钟，若上游给出的 `Retry-After` 更长则按该值等待。
到期后，下一个允许选择 WS 的新请求会重新尝试 WS。期间的 HTTP 流量不延长冷却，同一次请求的重试不触发恢复。
握手返回 `426` 时保持会话级 HTTP/SSE，空闲 8 小时后释放状态。
协议预热和连接内续接仍要求 WS，消息超限只影响当前请求

内建 xAI 对非生成预热返回 `400 unsupported_prewarm`

##### 消息大小与回退

OpenAI Responses 上游 WS 按握手响应头 `x-codex-websocket-max-message-bytes` 声明的上限，
检查最终 `response.create` 文本的 UTF-8 字节数。允许发送的文本超过 1 MiB 时，每 1 MiB 分一帧，接收方仍收到一条消息。
超过握手声明的消息上限时，Codex OAuth 和 Responses API Key 的新链可在上传正文前改用 HTTP/SSE，等于上限仍可发送。
Codex OAuth 和 Responses API Key 的持久化续接及未知外部 previous ID 也可回退。
该上限只属于当前上游连接；响应头缺失或无效时不预判超限。显式 warmup 保持 WS 合同，超限时
返回 `websocket_message_too_large`，不重复发送或改用 HTTP

每次正文分片写入并刷新后重新计时，连续 300 秒未完成一个分片会触发 `send_timeout`。
上传期间网关持续读取上游帧并回复 Ping，心跳不会重置上传计时。上游在本次请求开始发送后、首条响应文本前返回关闭码
1009 时，采用与握手超限相同的传输选择。显式 warmup 保留上游关闭错误。收到响应文本（含元数据）后
再收到 1009，网关保留原错误，避免重复执行。单独的断管或 TCP 重置按传输失败处理

超过当前连接上限的 connection-local WS 续接会返回 `400 previous_response_not_found`。
上游 HTTP/SSE 在 `store=false` 下成功后，若网关已记录该响应需要完整重放，HTTP 和 WS 客户端携带其
`previous_response_id` 继续生成时也会收到同一错误。客户端应清除旧 ID，
携带完整历史及工具调用／输出重试。官方 Codex 支持重连 WS 后完整重发，也可能按自身重试预算
切到 HTTP；其他客户端需要自行实现此合同。代理不缓存 transcript，不把增量输入当作独立新链，
连接内续接失去原连接时仍需客户端恢复

OpenAI 因大小走 HTTP/SSE 且需要完整重放的请求，在
`response.completed` 成功写出并完成结算后，以关闭码 1000 正常关闭空闲的下游 WS。
客户端在新连接上发送完整输入（含工具调用和结果），省略 `previous_response_id`。
已接收的后续请求按序处理，若增量先到，仍按 `400 previous_response_not_found` 恢复。启用 WS 帧中间件时保留连接

### 响应标识与错误头

调用 `/v1/responses`、`/v1/chat/completions` 等接口时，如果网关无法确认本次请求的授权仍然有效，
会在发送上游前返回 `503 runtime_configuration_unavailable`。例如，请求上传或排队期间管理员修改了
Key 配置，网关无法继续使用请求开始时的授权。新请求使用已禁用的 Key 仍返回 `401`。

生成请求、Messages 输入计数、Images 和 Search 的 HTTP 响应在建立模型执行后返回两个关联 ID，OpenAI 与 xAI 规则相同：

- `x-gateway-request-id` 为模型执行 ID
- `x-request-id` 按 `x-request-id`、`x-oai-request-id`、`x-openai-request-id`、`x-ms-request-id`
  顺序取有效上游值；全部缺失、为空或不可读时取模型执行 ID

错误正文读取失败时仍返回已知上游 ID 与允许下发的会话头（如 turn state）。只有在建立执行前拒绝请求时才使用中间件的入口关联

网关合成的 WebSocket `response.metadata` 采用相同的 ID 选择顺序。失败响应仅关联本次失败，
不沿用先前握手或会话的 request ID

WebSocket 在交付业务事件前合成的错误保留已确认的失败状态和结构化 `message/type/code`，容量恢复按[重试规则](#容量拒绝与重试)处理。缺少结构化错误时使用安全提示。错误的 `headers` 携带允许下发的响应头，优先返回失败的上游 request ID，缺失时使用网关关联 ID。`x-gateway-request-id` 单独标识网关请求

### 模型目录

#### Messages 目录

携带 `anthropic-version` 请求头时，`GET /v1/models` 返回 Messages 模型目录：
`{ data, first_id, last_id, has_more }`，单条模型使用 `type: "model"`、`id`、`display_name` 和 `created_at`
列表与详情只展示当前 Key 的账号能通过 Messages 调用的模型及其别名。未知发布日期使用 Unix epoch，未知能力和 Token 上限为 null

该格式支持 `after_id`、`before_id` 游标和 `limit`，默认每页 20 条，范围 1–1000；未知游标或无效限制返回 400
`GET /v1/models/{model_id}` 使用同一显式协议头选择格式和错误合同，不根据 User-Agent 猜测协议

#### OpenAI 与 Codex 目录

未携带 `anthropic-version` 时，`GET /v1/models` 返回 OpenAI 兼容列表 `{"object": "list", "data": [...]}`。`Authorization` 和 `x-api-key` 仅用于鉴权，不选择目录协议。混合分组得到当前 Key 可见的各平台模型并集，同名 ID 只出现一次。
携带非空 `client_version` 查询参数时，返回 Codex 专用目录 `{"models": [...]}`

OpenAI Provider 使用后台按账号发现的目录，客户端版本只选择输出格式。同名模型优先使用当前 Key 可见的 Codex OAuth 条目。
除别名外，原生模型保留 `base_instructions`、`model_messages`、`service_tiers` 等上游字段、未知嵌套值以及显式 `null` 和字段缺失的区别

API Key 上游返回完整 Codex `models` 目录时沿用该合同；仅返回普通 `data` 模型列表时使用通用画像，
未提供的推理能力保持未知，不补充推理档位。已知的专用生图、Live／Realtime 和语音合成模型以 `visibility: "hide"`
保留在 Codex 目录中，且不出现在默认选模列表。其他 ID 保持可见；此规则不影响普通模型列表或直接调用。
模型别名仅替换 `slug`，不替换上游展示名、提示词、能力或 `priority`；别名列在原生模型之后，原生模型的顺序不变。
目录按当前路由快照的模型存在性及账号模型政策过滤，避免公布已知无法路由的模型；新模型需待后台目录对账后进入列表。
xAI 没有 Codex 原生目录，使用官方 CLI proxy 当前目录生成通用画像。推理菜单读取
`reasoning_efforts` 对象列表，默认值只取菜单中的显式标记；缺失时保持未知

Codex 目录按当前 Key 的 Responses 执行能力筛选。只绑定内置 GenAI 或 Messages 账号、且未绑定 Responses 适配器时，目录为空。适配模型须有绑定账号在当前 Key 范围内，且允许其目标模型

已知模型只路由到明确提供该模型的 Provider，账号不可用时不转发给其他平台的未知模型通道。
未知模型只在当前范围与路由约束下存在唯一 Provider 透传候选时发送；无法确定归属时返回不可用错误，
可通过 Client Key 分组限定目标平台。Provider 在选号时检查账号模型政策与目录资格，
具体边界见[账号模型限制](#账号模型限制)；ChatGPT OAuth 账号不接受 Grok 模型

OpenAI 聚合当前 Key 范围内合格账号的目录。每个账号只贡献其模型政策允许的条目；
同名模型优先采用 OAuth 原生对象，其次采用 API Key 的完整 Codex 对象，再使用普通模型 ID。
同类来源按账号 ID 排序，保留各来源的上游条目顺序。其他字段沿用首选来源

Daybreak 档位取当前 Key 获准的同名模型来源的并集，仅公布路由快照已支持的档位。按公开模型名排除由适配器接管的账号，原名与别名的结果可能不同。存在可用档位时，`available_access_programs.daybreak_availability` 为 `available`

后台刷新失败或超时保留该账号最后成功的结果。当前范围没有任何可用的已知目录时返回 `503 model_catalog_unavailable`。
成功读取但全部条目被账号政策过滤时返回空列表。
适配器声明同名模型时，其可见画像只替换 Provider 生成的通用画像，保留原位置和原生 Codex 对象。仅由插件提供的可见模型按声明顺序追加到所属 Provider 的条目之后

服务启动时批量恢复账号目录；目录读取只检查本地账号资格和 Client Key 范围，不等待上游查询。
成功的 Codex 目录响应带 `Cache-Control: private, no-store`。目录经过权限筛选、别名映射和多账号聚合，单个账号的版本无法标识这份目录。网关保留上游版本提示用于核对账号目录，在 [Responses 交付时](#openai-透传)移除这些提示

`service_tiers` 中的 `name` 用于生成 `/fast` 等命令，`id` 用作请求的 `service_tier` 值。
上游未声明档位或返回空数组时，网关不补充档位。档位更新后，客户端需重新加载模型目录

Codex 专用目录中的 `context_window` 与 `max_context_window` 分别表示默认上下文窗口和客户端本地
覆盖的上限。OpenAI Provider 原样保留上游对应字段，缺失与 `null` 不互相转换；网关不通过部署配置
覆盖这些值。Codex 客户端配置 `model_context_window` 后，按该值与非空 `max_context_window` 的较小值
使用窗口；上限为空时保留客户端本地值。xAI 默认窗口取 `context_window`，缺失时取 `context_windows`
中的首个有效值；覆盖上限取默认窗口和可选窗口的最大值，只有标量时以该值作为上限

#### GenAI 目录

`GET /v1beta/models` 和 `GET /v1beta/models/{model}` 返回当前 Key 能在原生 GenAI 入口调用的模型及别名。模型名为 `models/{id}`，`supportedGenerationMethods` 只列授权账号具备的操作。其他账号支持的同名模型不会为当前 Key 增加能力

| 请求 | 结果 |
| --- | --- |
| 普通列表 | 按模型 ID 排序。支持生成时列出 `generateContent` 和 `streamGenerateContent`，仅支持计数时只列 `countTokens` |
| AGY 列表（User-Agent 以 `antigravity/hub/` 或 `antigravity/cli/` 开头） | 返回生成模型选择器，按上游声明顺序展示聊天与生图型号。Cloud Code 的顺序来自 `agentModelSorts` 和 `imageGenerationModelIds`。AICode 的顺序来自 `agySurfaceConfig` 中的 agent、tieredFlashLite、tieredFlash、tieredPro 和 imageGeneration 体验组，禁用的体验不参与路由 |
| 详情 | 重新检查当前 Key 的账号和模型范围。选择器隐藏的辅助型号仍可按 ID 查询和调用。未找到或不可见时返回 Google RPC 格式的 404 |

列表支持 `pageSize` 和 `pageToken`，也接受 `page_size` 和 `page_token`。页大小默认 50，0 使用默认值，超过 1000 按 1000 处理。沿用相同页大小和上一页的 `nextPageToken`，末页省略该字段。负页大小、无效游标、页大小改变或游标对应的模型已不可见时返回 400

目录查询不发起上游模型请求。成功响应带 `Cache-Control: private, no-store`。单个原生对象来自获准账号，保留未知扩展字段；账号额度另行查询，缺失的版本及 Token 上限保持缺失。分组档位、实际选型与输出上限见[原生生成](#antigravity-客户端原生生成)，聊天型号合并与标签展示取决于客户端支持

### 透传与错误恢复

#### OpenAI 透传

**Responses 同协议转发**

- 除[正文兼容](#正文兼容)、[身份归一](#请求头与身份)、模型映射和显式策略外，保留未知字段与顺序。`reasoning.effort` 的数字及扩展值交上游判断。response ID 不限 UUID 或长度
- SSE 和 WebSocket 业务事件默认按原字节转发。除客户端错误兼容、响应头隔离和原生续写额度恢复外，不按观测结果改写错误信封或允许下发的头值
- 成败响应头及 `response.metadata`、`codex.response.metadata` 的 `headers` 均移除 `x-models-etag`、`x-model-etag`，避免单账号版本触发聚合目录反复刷新。保留业务内容，隔离凭据、账号身份及逐跳头。其他端点不套用目录规则
- 原始 SSE 心跳、旁路解析失败的未改写内容和 WS 文本不算协议失败。插件改写后仍验必要关联

**Images**　固定 OpenAI，旁路读取原始 JSON 模型，按[账号模型限制](#账号模型限制)选号，复核插件改写后的模型。不映射模型或重建正文。选号、换认证头及路由不改正文，成功和非容量失败均原样返回

Images 排除已知为 Free 套餐的 OAuth 账号；套餐缺失或未知时不推断为 Free，API Key 账号不套用该套餐规则。
其余账号仍需满足模型限制、额度等调度条件，实际生图权限由上游决定

`/v1/alpha/search` 使用相同的 OpenAI Provider 原生端点边界：模型不映射，正文除会话 `id` 的账号归一及显式请求策略外原样转发，
Provider 旁路读取请求中的 `model`，按[账号模型限制](#账号模型限制)选号。
`x-codex-turn-metadata` 在移除客户端账号身份并按选中账号重写 installation ID 后转发；上游账号
Authorization、Cookie 和 account ID 由代理管理，客户端标识与版本遵循[客户端身份设置](#provider-客户端身份)。
Images 与 Search 保留通过现有过滤规则的普通业务请求头及多值字节；Responses 原连接的 turn state
不随独立端点转发，turn metadata 仍由所属端点按当前账号处理。
模型名按[模型映射](#模型映射)解析。分组限制可用账号与模型，不改写请求的模型名

#### xAI 适配

xAI Provider 通过 OAuth CLI 代理的 HTTP/SSE 接口使用原生 Responses wire，当前不接入原生 WebSocket，只有 Chat 请求装配直接转换。上游结构化错误的 message/code/type 可透出，内嵌的账号指纹 UUID 脱敏。
模型名完整保留，不剥离前缀；别名使用显式模型映射。目录读取失败返回错误，不用硬编码型号补全能力

原生 Responses 请求的 `reasoning.effort`、工具声明和搜索过滤条件随正文交给 xAI 校验，响应保留原始 SSE 帧

网关的 xAI 续接状态只保存账号和上游 session ID，不缓存输入、输出或 `instructions`。
`input`、`instructions` 和 `store` 按本次请求转发；原生续接固定原账号。
续接失效时返回 `previous_response_not_found`，要求客户端携带完整历史重发；网关不拼装或自动重放历史

下游使用 CPR API Key，上游鉴权和账号身份取自所选 OAuth 账号，客户端标识与版本遵循[客户端身份设置](#provider-客户端身份)。
上下文压缩控制、轮次等业务扩展头保留原始多值字节，HTTP 传输头由 transport 管理。
显式 `prompt_cache_key` 优先，其次读取 `x-grok-session-id`、`x-grok-conv-id`；会话与 `x-grok-conv-group-id` 均按 Client Key 隔离后发往上游。
已知切号时清理 `traceparent`、`tracestate`、`sentry-trace`、`baggage`，其余业务扩展头继续透传

原生 Responses 与 Chat 均不透传下游的反代来源头：`Forwarded`、`X-Forwarded-*`、`X-Real-IP`、
`True-Client-IP`、`CF-*`、`Via`、`CDN-Loop`；浏览器和 SDK 环境头 `Origin`、`Referer`、
`sec-ch-ua*`、`sec-fetch-*`、`x-stainless-*` 也不透传。`Accept-Language` 与其他业务扩展头保留原值

上述过滤只针对客户端原始请求头，受信中间件的显式改写沿用插件合同。
网关不主动补写地区、经纬度、时区或本机工作目录；客户端放入正文的信息仍随正文转发

#### 容量拒绝与重试

OpenAI HTTP 与 WebSocket 每请求共享 **4 次建连、30 秒**。仅在请求未发出且建连短暂失败时恢复。证书、TLS 协议及配置错误除外。取消或超时立即停止等待

| 条件 | 处理 |
| --- | --- |
| HTTP 握手中断（EOF、TCP 重置等） | 原账号从 200 ms 起指数退避，抖动 ±10%。可换号且还可建连至少两次时，首次重试最多用剩余时间的一半 |
| WebSocket 新请求连接被拒、网络不可达等 | 原账号退避重试 |
| 再次失败 | 按调度规则重选。无替代账号、固定账号或换号预算不足时，原账号可用剩余预算 |
| 确认代理入口不可达 | 本请求跳过绑定相同主机和端口的账号，无替代则返回原错误。新请求正常选号 |

**轮次重试**　推理请求含有效逻辑线程、轮次及 `request_kind=turn` 时，按 Client Key 隔离失败状态。「同账号重试后返回错误」终态失败后，5 分钟内同轮次再命中该策略直接返回错误。失败续期，成功解除。身份缺失、过期或存储不可用时沿用原策略。其他策略不变。此限制无法判定客户端重试意图，见[请求生命周期](architecture.md#4-数据面请求生命周期)

**模型冷却**　OpenAI 原生 `turn_rate_limit_exceeded` 按账号和上游模型冷却 `Retry-After` 指定时长，缺失时用 60 秒。并发成功不提前解除

- 新请求避开受限组合，其他模型与已输出请求不受影响。已有会话按亲和、固定归属及排队策略处理，可重选则换号，后代线程跟随主会话等待，固定账号普通冷却返回剩余等待时间
- 本次保留原错误与 `Retry-After`，不自动重放。客户端按自身预算等待

OpenAI 上游返回结构化 `tool_rate_limit_exceeded`（如 `/v1/alpha/search` 触发 `web_search_image` 工具限流）时，网关将其视为工具级限流，保留原始错误并直接透传，不触发重试、换号、账号冷却、模型冷却或 WebSocket 连接池驱逐

##### 流式交付与重试边界

`/v1/responses` 流式请求尚未发出数据或心跳时，若上游 WS `error` 明确返回 400，
且网关判定为普通请求参数错误，客户端收到 HTTP 400 和原始 `error` 对象。
已发出数据或心跳时，同一错误通过 SSE `response.failed` 和 `[DONE]` 结束。
上游 WS `error` 转为 SSE `response.failed` 时，事件级的有效 `Retry-After` 同时放入
`response.error.headers`，供客户端读取；错误对象已有有效重试头时优先保留

Responses 的 HTTP/SSE 与 WebSocket 按顺序即时交付正常事件，不暂存前导等待后续输出。
未启用中间件，或仅挂载 `request` 中间件且原样透传未读取的响应正文时，
无输出的 `response.created`、`response.in_progress`
及 `codex.response.metadata`、`codex.rate_limits` 元数据交付后仍可按已有安全条件重试，
客户端可能收到下一次尝试的新 `response.created`。
其他事件也立即交付，但会关闭透明重试窗口，后续前导事件不再恢复重试资格。
插件读取正文后，即使逐帧返回原文，首批交付也会关闭透明重试窗口。
错误事件先按既有重试规则处理，无法重试时交付错误

OpenAI Responses 转为 `/v1/chat/completions` 流时，网关收到首个无输出的 `response.created` 或 `response.in_progress` 就发送
`role: assistant`。符合上述条件时，单独的角色帧保留重试和换号资格。
重试沿用同一 Chat 响应 ID 和创建时间，角色帧只发送一次。正文、推理或工具调用等实际输出交付后不再透明重试

等待受[请求期限](#请求期限)及传输超时约束。WebSocket 独立 Ping 保活。Responses HTTP 流通过准入后，下列规则覆盖中间件及上游等待

- **首次心跳前**　可返回最终 HTTP 状态及响应头。连续 15 秒无输出则提交 `200` 和 SSE 注释，等待期间每 15 秒一次
- **首次心跳后**　无法补发上游或插件响应头。失败以 `response.failed` 和 `[DONE]` 交付，`Retry-After` 转入 `response.error.headers`。心跳不计业务输出，保留原有安全重试窗口
- **客户端超时**　SSE 注释和 WS Ping/Pong 不重置 Codex 的 `stream_idle_timeout_ms`（默认 300 秒）。长请求须持续收到真实事件，或同时调整客户端与上游传输的空闲预算

##### 同账号重试与退避

WebSocket 已连接、尚未交付有效输出时断线或超时，可按 `stream_max_retries` 做同账号、有退避的尽力重试
（默认最多 5 次），耗尽后仅在请求允许时改用 HTTP。已发送或发送结果不明不单独阻止这项恢复；
次数限制不保证上游只执行一次，诊断保留原始发送状态。精确连接续接、显式终止拒绝、已观测的
外部副作用和下游提交仍限制恢复；取消与请求截止时间随时终止等待

`maxSameAccountRetries` 限制单个请求在每个账号上的额外重试次数，默认 3，取值 0～31。首次尝试不计入，0 表示直接执行耗尽动作。
下表中的 OpenAI 拒绝共用该次数，仅在允许安全重放且尚未交付不可重放输出时重试。建连、传输恢复与凭据续期沿用各自的限制

| 上游拒绝 | 没有有效 `Retry-After` 时的退避 | 耗尽动作 |
| --- | --- | --- |
| `server_is_overloaded`、`slow_down` 或明确模型容量不足 | 500ms 起步的指数退避，单次最多 8 秒 | 在[换号次数](#账号亲和与换号)内尝试其他账号 |
| 普通 `503` 且 `error.code=server_error` | 500ms 起步的指数退避，基准最多 2 秒，每次追加 `[50ms, 250ms)` 等待 | 返回最后一次上游错误，不因此换号 |

有效 `Retry-After` 优先，接受秒数、HTTP 日期和零延迟，不受本地退避上限截断，也不追加随机等待。
流内失败事件使用相同解析规则，WS 同账号传输重试与转 HTTP 回退也遵守服务器建议；等待受请求截止时间和取消约束，
重试受[请求总尝试次数](#账号亲和与换号)约束。

`maxRetryAfterSeconds` 限制网关接受的单次服务器建议等待，默认 240 秒，取值 0～4,294,967,295。
等于上限仍按建议等待。上限为 0 时，所有正数建议都算超限。未提供有效建议时继续使用原有退避。
建议超限时，默认跳过同账号等待，按该错误的耗尽动作尝试换号或返回错误。

通用设置中的以下两项仅对 Provider 明确支持的场景生效。当前 OpenAI 在上游明确过载或容量不足、建议等待超限且允许安全重试时使用这套策略。普通 `503`、本地排队失败和传输恢复沿用各自的规则。

- `overloadWaitAction` 指定过载等待超限后的处理方式，支持以下三个值。
  - `return_error`（返回错误）直接返回上游错误和原始等待建议，网关不等待、不重试、不换号。
  - `switch_account`（尝试换号，默认）跳过同账号等待，允许换号时尝试其他账号，无法换号时返回错误。
  - `retry_same_account`（同账号重试）由网关在当前请求内按手动间隔重试，次数用完或上游禁止同账号重试时执行耗尽动作。重试成功时只返回成功结果，不附加先前失败的等待建议。
- `overloadRetryDelaysSeconds` 默认 `[30, 60, 120]`。按顺序填写非负整数秒，允许重复，标签数量不受重试次数限制。`0` 表示立即重试，空列表表示跳过同账号退避并执行耗尽动作。按当前账号已用的重试次数取值，超出列表时沿用最后一项。若允许重试 3 次且填写 `[2, 5]`，三次分别等 2、5、5 秒。多填的间隔不会增加次数。

等待仍受取消、请求截止时间和总尝试次数限制。设置保存后对新请求生效。最终失败时保留上游原始等待建议。

对于依赖原连接的 OpenAI 原生续接，只有在有效输出前、上游允许安全重试且能再次取得匹配上一轮响应的原连接时，才在原账号重发增量。
需要换号时，网关按换号预算排除原账号并迁移绑定，再返回 `previous_response_not_found`，由客户端携带完整历史在替代账号开启新链。

上游错误对象 headers 中的 `x-retry-metadata: NO_MORE_RETRY` 表示拒绝继续重试当前账号。
此时无论 `Retry-After` 长短，都跳过同账号退避和同账号传输恢复。
过载建议超限且选择「返回错误」时直接返回错误，其余情况按上表的耗尽动作处理。
没有其他可重试账号、换号预算或安全重放条件时，同样返回该次上游错误。

已发送的容量失败计入[调度健康分](architecture.md#智能调度)，可用账号亲和优先。不触发全局熔断或判额度耗尽，冷却由[错误保护](#账号错误保护)决定

| 上游结果 | 客户端收到 |
| --- | --- |
| `server_is_overloaded`、`slow_down` | `server_error`，HTTP 或 WS 包装状态为 `503`。Provider 确认初始容量不足但无对应码时也返回 `503` |
| SSE/WS `response.failed` | 保留消息、响应 ID 及业务字段。无法消费的裸 `error` 转为 `response.failed` |
| 等待提示 | HTTP 和 Responses 错误事件保留 `Retry-After`、`retry-after-ms`，含换号后要求重发的情形 |
| `flex_unavailable` | 保留原错误，终止请求，不自动重试、切换传输或冷却账号 |

仅在 API 出口转换，内部上游状态、等待提示、错误码、事件与计量不变。客户端自行有限重试或恢复已开始输出的请求，网关不据此重放

#### 额度耗尽与续写

OpenAI Responses 在 HTTP 429、WebSocket 握手 429 或流内错误（无状态码或 429）中返回
`api_key_spend_limit_exceeded`、`project_spend_limit_exceeded` 或 `organization_spend_limit_exceeded` 时，
网关保留原码并终止本次请求，包括原生续写。仅本次选中的上游账号记为额度耗尽，`Retry-After` 不触发重试或临时冷却。
调整上游预算后，可在管理端对已启用的 API Key 账号执行强制恢复

其他明确额度耗尽按账号、模型或模型组隔离，可[安全重选账号](#账号亲和与换号)。WebSocket 握手返回的额度耗尽同样适用，长 `Retry-After` 不触发同账号传输恢复等待

Client Key 日周预算超限返回 `429`，`error.type` 为官方额度耗尽类型 `usage_limit_reached`，
`error.code` 分别保留 `key_daily_budget_exceeded` 与 `key_weekly_budget_exceeded`，`Retry-After` 指向预算重置边界。
下游按官方错误类型确认额度耗尽，由互联预算同步确认恢复，不写普通限流冷却；普通 429 限流仍独立处理

OpenAI 选号阶段确认本次可选账号全部额度耗尽时，HTTP 返回 `429`，WebSocket 错误帧返回
`status: 429`，两者的 `error.type` 与 `error.code` 均为 `usage_limit_reached`。Codex 停止本轮自动重试，
按 `error.resets_at`（Unix 秒）显示本地重试时间。HTTP 的 `Retry-After` 和 WebSocket 的
`headers["retry-after"]` 与 `error.resets_in_seconds` 一致，均为向上取整的剩余秒数

同一账号有多个额度窗口耗尽时，取最后一个阻塞窗口的重置时间，再取本次可选账号中最早的已知恢复时间。
无法确定未来重置时间时省略这些时间字段。错误消息不包含账号、套餐或路由信息

空账号池、认证失效、临时容量不足，以及仍有正常账号因 HTTP/SSE 配置无法承接 WS 请求的混合原因，不按整个账号池额度耗尽处理。
仍有其他可用 Provider 或可安全恢复的续写时，网关先按现有路由规则尝试恢复

带 `previous_response_id` 的 OpenAI 原生续写仍绑定原账号。若该账号明确拒绝请求且额度已耗尽，
并且请求仍可安全重放、尚无语义输出，网关隔离该账号。HTTP 尚未提交时返回 `400` 和
`previous_response_not_found`。WebSocket 错误帧返回 `status: 400` 和相同错误码，
包括仅交付了[可重放前导事件](#流式交付与重试边界)的情况。
支持该恢复协议的客户端应去掉 `previous_response_id`、携带完整历史重试，由正常调度选择可用账号；
官方 Codex 的 WebSocket 客户端支持这一流程。其他客户端需要自行处理，网关不会跨账号发送原增量输入。
普通限流、容量不足、发送结果不明以及已经交付输出的失败不触发此转换

### API Key 额度查询

`GET /v1/usage` 使用同一数据面入口认证，默认传入 `Authorization: Bearer <Client Key>`；
启用入口认证插件时可查询其映射 Key 的额度。不接受会话 Cookie、管理 API Key 或查询参数。
只返回当前 Key 在内置与插件平台共用的日、周额度，不包含明文 Key、账号资料或其他 Key 的数据。查询本身不执行模型推理、扣费或占用推理并发/RPM，
不更新最近使用时间或开启预算窗口；额度耗尽后仍可查询。已配置的入口认证和 request 中间件仍按授权执行

成功响应直接返回以下 JSON，所有响应带 `Cache-Control: no-store`：

```json
{
  "unit": "USD",
  "daily": { "total": "1", "used": "0.640001", "remaining": "0.359999", "resetsAt": "2026-09-21T16:00:00Z" },
  "weekly": { "total": "5", "used": "2.35", "remaining": "2.65", "resetsAt": "2026-09-27T16:00:00Z" }
}
```

金额使用十进制字符串，`total` 为当前周期限额，`used` 为该周期已结算金额，`remaining` 为限额减已用且最低为零。
不限额时 `total`、`remaining` 均为 `null`，仍返回已用金额。`resetsAt` 为 RFC3339 窗口结束时间。
原生窗口尚未开启或已到期时，`resetsAt` 为 `null`，`used` 为 `"0"`；显式窗口到期后仍返回已结算金额和结束时间。
默认按部署时区的自然日或首次使用起的七个本地日历日划分，手动重置、对齐账号或插件设置的窗口采用[各自的起止时间](#限额与调度)。
修改限额、管理员重置和费用结算均复用现有 Key 账本，不从请求日志重算余额

缺失、非法、已禁用或已删除的 Key 返回 OpenAI 风格 `401` 错误；未知查询参数返回 `400 invalid_usage_query`，
读取账本失败返回 `503 usage_unavailable`，不会用零余额掩盖故障

### CPR 互联只读协议

`GET {api_base}/cpr/link` 使用推理 Key 查询当前授权范围内的只读快照，不接受查询参数。
响应直接返回 JSON，所有状态均带 `Cache-Control: no-store`。第三方项目或插件可独立实现此 HTTP 协议，无需依赖 CPR 插件 SDK

#### 版本与可选能力

| 顶层必填字段 | 合同 |
| --- | --- |
| `object` | 固定为 `"cpr.peer"` |
| `schema_version` | 固定为 `3`，接入端只接受此版本 |
| `capabilities` | 当前密钥获准公开的能力名称列表，最多 32 项；未知能力可以忽略 |
| `observed_at` | 本次快照组装时间，RFC3339 UTC 时间 |
| `expires_at` | 快照到期时间，必须晚于 `observed_at`，且不超过其后 30 分钟 |

`usage`、`key_limits`、`pool`、`quota`、`models` 按能力独立提供，未提供的数据块直接省略。
接入端只消费已声明能力的数据，缺失值保持未知，不解释为零余额、空池或额度恢复。
未知字段可以忽略；只读协议不公开部署标记，连接由本地账号及其凭据、出口版本识别

| 能力 | 对应数据 |
| --- | --- |
| `key_usage` | `usage`：当前认证 Key 的预算访问结论与可选金额窗口 |
| `key_limits` | `key_limits`：当前认证密钥公开的并发上限和 RPM |
| `pool_summary` | `pool`：账号数量、互斥状态计数及可选套餐分布 |
| `quota_windows` | `quota.accounts`：匿名账号及各自额度窗口 |
| `model_availability` | `models`：按当前 Key 公开的模型额度汇总，可独立于账号明细提供 |

提供请求限制和预算访问结论的响应示例：

```json
{
  "object": "cpr.peer",
  "schema_version": 3,
  "key_limits": { "max_concurrency": 5, "requests_per_minute": 60 },
  "capabilities": ["key_usage", "key_limits"],
  "observed_at": "2026-11-01T12:00:00Z",
  "expires_at": "2026-11-01T12:05:00Z",
  "usage": {
    "status": "available",
    "observed_at": "2026-11-01T12:00:00Z",
    "data": { "allowed": true }
  }
}
```

#### 密钥请求限制

`key_limits` 形如 `{"max_concurrency":5,"requests_per_minute":60}`。上游可省略整个对象或其中任一项。已提供的值为非负整数，零表示该项不限；缺失表示未知。
限制适用于整个密钥，有效期随顶层快照

#### Key 预算

`usage.status` 为 `available`、`unavailable` 或 `unknown`，未知状态按 `unknown` 处理。
`available` 表示数据可用，不表示预算尚有余额；没有可用数据时可省略 `data`。
`usage.observed_at` 是预算的原始观测时间，缺失或过期时不能据此改变账号资格

`usage.data.allowed` 是上游预算账本给出的访问结论，`false` 表示金额耗尽或当前不在允许消费的窗口内。
接入端以明确的 `allowed` 为准；缺失时，有效窗口中的 `limit_reached: true` 只能证明耗尽，不能据此推断恢复。
金额只供展示，不从 `total`、`used` 或 `remaining` 计算账号资格

需要公开金额时，在 `usage.data` 中提供 `unit` 和 `windows`：

```json
{
  "unit": "USD",
  "allowed": true,
  "windows": [
    {
      "key": "monthly",
      "label": "月额度",
      "window_seconds": 2592000,
      "limit_reached": false,
      "total": "100",
      "used": "20",
      "remaining": "80",
      "reset_at": "2026-11-30T12:00:00Z"
    }
  ]
}
```

- `windows` 只包含实际提供的周期，可以省略或为空；不要求提供日、周窗口
- 每个窗口的 `key` 必填且在该预算中唯一，使用稳定的机器标识；`label` 可选，省略时展示 `key`
- 提供金额窗口时 `unit` 必填，表示统一计费单位，如 `USD`；仅提供 `allowed` 时可以省略
- `used` 是必填的非负十进制字符串，`total` 与 `remaining` 使用相同格式；不限额时两者为 `null`
- `window_seconds` 是可选的正整数，表示本次周期的秒数；`reset_at` 是可选 RFC3339 时间。仅当两者均有效时，接入端可按窗口边界关联本机用量
- `limit_reached` 可省略，省略表示没有明确的窗口耗尽结论；重置时间已过意味着观测过期，不意味着预算已恢复

#### 账号池、额度与模型

`pool` 必须包含 `account_count` 与 `states`。`states` 包含 `ready`、`cooldown`、`exhausted`、`disabled`、`error`、`unknown` 六项非负整数，
各项互斥且总和等于 `account_count`。可选 `observed_at` 表示池观测时间；可选 `plans: [{ name, count }]` 表示套餐分布，
套餐总数不能超过账号数，不返回账号与套餐的逐项对应关系

`quota.accounts` 保留匿名账号及各自窗口。账号示例：

```json
{
  "id": "df306c3718c99d3615352e41d32751d3",
  "models": ["gpt-5.4"],
  "observed_at": "2026-11-01T11:58:00Z",
  "expires_at": "2026-11-01T12:28:00Z",
  "windows": [{ "key": "weekly", "window_seconds": 604800, "used_percent": 47, "reset_at": "2026-11-07T16:00:00Z", "limit_reached": false }]
}
```

账号的 `id`、`models`、`windows` 必填，匿名 `id` 在同一 Key 下稳定，不能当作接入端的本地账号 ID。
观测时间可省略，但缺失或过期时不能参与调度判断。返回结果不含 Key、邮箱、账号名称、代理或凭据正文

| 账号窗口字段 | 合同 |
| --- | --- |
| `key` | 必填，额度桶内稳定的窗口标识 |
| `group` | 可选的分组标识，省略时为 `general` |
| `limit_id` | 可选的额度桶标识；同账号的窗口按 `limit_id` 分桶，缺失时按 `group` 分桶 |
| `label`、`limit_name` | 可选的窗口与额度桶展示名；窗口名省略时展示 `key` |
| `role` | 可选展示角色：`primary`、`secondary`、`monthly`，未知值不指定角色 |
| `window_seconds`、`used_percent`、`reset_at` | 可选的周期秒数、已用百分比（0～100）与 RFC3339 重置时间 |
| `limit_reached` | 是否明确触顶，省略时不标记触顶 |

不同账号或周期的百分比不能相加，不能推算 Token 总额，也不能用本地请求用量填充上游额度

`models` 条目形如 `{ "model": "gpt-5.4", "coverage": "complete", "state": "available", "observed_at": "...", "expires_at": "..." }`。
`coverage` 为 `complete` 或 `partial`，`state` 为 `available`、`exhausted` 或 `unknown`。
只有该模型所有候选的资格与额度都明确、有效且全部耗尽，才能给出 `complete + exhausted`。
它是通用模型额度参考，不承诺 Images、Live 等操作的额外资格或即时容量；缺失、过期或部分覆盖保持中性，
请求仍需执行当前节点的正常授权与调度

#### 有效期与数量限制

顶层快照默认有效期 5 分钟，CPR 接入端仅将最近 5 分钟组装且未到期的快照用于访问与调度判断。
预算观测有效期为 5 分钟；账号与模型可提供各自的 `expires_at`，省略时按观测后 5 分钟处理，最长不得超过 30 分钟。
各组件保留原始观测时间，并受重置边界约束，不因查询或转发而更新；新的顶层时间不能延长旧观测

接口不分页，不截断账号集后声称完整。账号最多 3000 个，预算窗口和账号额度窗口分别最多 6000 个，
模型最多 2000 个，响应最大 4 MiB。窗口标识、展示名和额度桶标识不得为空或包含控制字符，最多 256 字节；
`group` 最多 128 字节，`unit` 最多 16 字节。可选字段没有有效值时省略

#### CPR 内置共享规则

CPR 默认路径为 `/v1/cpr/link`，使用同一数据面入口认证，不接受 Cookie 或管理 API Key。
只有当前 Key 显式开启 `peerSharing.enabled` 且绑定非空分组时可查询。
查询不执行推理、占用推理并发/RPM、更新最近使用时间或刷新上游；预算耗尽后仍可查询

| 共享配置 | 导出内容 |
| --- | --- |
| `enabled` | `key_limits` 与 `key_usage`，包含密钥请求限制、明确访问结论及本地日、周美元账本；金额与周期口径见 [API Key 额度查询](#api-key-额度查询) |
| `sharePool` | `pool_summary` |
| `sharePlans` | 已公开账号池中的 `pool.plans` |
| `shareQuota` | `quota_windows` 与 `model_availability` |

套餐分布使用账号页的套餐展示名。账号已有套餐 ID 但缺少展示名时，也会读取已保存的额度快照。Antigravity 使用 Google 返回的 `paidTier.description` 或 `tierDisplayName`。缺少描述时保持未知，不按套餐 ID 推断档位。启用共享后，公开套餐构成只需 `sharePool` 和 `sharePlans`，无需公开额度明细。套餐未知的账号只计入总数

账号池和额度明细仅导出当前 Key 获准共享的本地直连账号。OpenAI 支持 Codex OAuth，Antigravity 支持 OAuth，xAI 支持 OAuth 和 API Key；查询不会递归读取其他节点。互联 Key 推理仍可使用授权分组中有相应模型能力的账号。
某个模型还有未纳入观测的候选账号时，其覆盖为 `partial`，不能据此断定该模型已耗尽。
这些开关和账号组织方式属于 CPR 内置实现；第三方通过自身授权规则生成协议数据

**推理防环**　HTTP 与 WebSocket 握手共用 `X-CPR-Route`。每个部署追加 32 位小写十六进制标记，以逗号分隔。遇本部署标记返回 `508 peer_routing_loop`，不限跳数

- 仅发送给当前连接已识别的互联节点。重启恢复识别结果前视为未知。普通或未识别的 API Key 上游、OAuth 及官方端点不带此头，末节点发往模型上游时剥离
- 全链路须完成识别，中间代理须保留该头。丢失路径后无法跨段防环。插件自行转发或改写目标时负责保留、追加与最终剥离，见 [SDK 出站准备](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#上游出站准备)

**查询限制**　每进程每个认证 Key 每分钟 30 次。聚合账号池、额度或模型时最多并发 8 次，仅查 Key 预算不占聚合名额。均不消耗推理配额

| 条件 | 响应 |
| --- | --- |
| Key 缺失、非法、禁用或已删除 | `401` |
| 未开启共享或无显式分组 | `403 peer_sharing_disabled` |
| 未知参数 | `400 invalid_peer_query` |
| 超出查询限制 | `429 peer_query_rate_limited` 和 `Retry-After`，聚合名额已满时等 `1` 秒 |
| 数量、响应大小超限或本地读取失败 | `503 peer_snapshot_unavailable` |

### 视频直传与读取

第三方客户端用同一把 `Authorization: Bearer <Client Key>` 调用以下三个 JSON 入口。
网关按[分组功能权限](#分组功能权限)检查视频理解，且只选择该 Key 可用的 OpenAI OAuth 账号。上游仍需允许视频工具。客户端自行组织工具调用，按需把工具结果交给模型。
这些接口不改变原版 Codex 的登录和工具发现逻辑，也不改变 `/v1/responses` 的输入格式。

1. 向 `/v1/openai/backend-api/files` 发起 POST，传入文件名、字节数和用途。文件大小限制由上游决定。
   视频可选字段有 `codex_model`、`codex_thread_id`、`codex_connector_id`（`connector_openai_video_tool`）和
   `codex_action_name`（`get_metadata` 或 `video_view`）。指定 `codex_model` 后，创建、确认和使用该文件时均检查账号与分组的模型限制。

   ```json
   {"file_name":"clip.mp4","file_size":95737,"use_case":"codex"}
   ```

2. 保存返回的 `file_id`，将原始文件直接 PUT 到 `upload_url`。带上上游返回的 `upload_headers`、
   `x-ms-blob-type: BlockBlob` 和准确的 `Content-Length`。不要向存储服务发送 Client Key、OAuth 凭据或 Cookie。
   上传和下载地址含临时授权，避免写入日志。
3. 向 `/v1/openai/backend-api/files/{file_id}/uploaded` POST 确认参数，通常传 `{}`。收到 `status: "retry"` 时稍后再确认。
   成功后保存最新的 `download_url` 供元数据查询使用。
4. 向 `/v1/openai/backend-api/ps/mcp` POST JSON-RPC 2.0 请求。可直接调用工具，也可先发
   `initialize`、`notifications/initialized` 和 `tools/list`。下游使用无状态 HTTP，网关本地处理
   `notifications/initialized` 和 `ping`。

   `initialize` 和 `tools/list` 需要当前 Client Key 可用的 OpenAI OAuth 账号。
   网关从本次上游握手读取 `serverInfo` 和协议版本。`tools/list` 优先用同一账号发现两类工具。
   当 Sound 账号不在视频理解授权范围内时，网关另选视频账号，分别读取上游分页并合并目录。每类工具只返回对应账号实际提供的白名单条目。
   视频工具为 `video_understanding.get_metadata` 和 `video_understanding.video_view`，另有五个 [Sound 工具](#sound-声音生成)。
   网关保留工具级 `_meta`，不返回分页游标或页面级 `_meta`。直接调用也检查白名单。视频工具始终使用文件所属账号。

   网关以 `2025-06-18` 发起上游握手，接受 SDK 已知且仍使用 `initialize` 的协议版本。
   同一上游会话内的后续请求使用协商版本，网关按下游请求 ID 返回 JSON 结果或错误。

查询元数据时，替换示例中的文件 ID 和下载地址。返回值含 `source_ref`、时长、尺寸和音轨信息。

```json
{
  "jsonrpc": "2.0", "id": 1, "method": "tools/call",
  "params": {
    "name": "video_understanding.get_metadata",
    "arguments": {"path": {"file_id": "file_example", "download_url": "<download_url>"}}
  }
}
```

也可以直接用已确认文件的 `sediment://{file_id}` 提取前两秒的画面和音频。
从 `result.content` 读取文本、图片和音频块。指定 `modalities` 可只取其中一种媒体。

```json
{
  "jsonrpc": "2.0", "id": 2, "method": "tools/call",
  "params": {
    "name": "video_understanding.video_view",
    "arguments": {"source_ref": "sediment://file_example", "start": 0, "end": 2, "fps": 1, "modalities": ["frames", "audio"]}
  }
}
```

创建文件、确认上传和调用工具时，网关保留上游业务参数及扩展字段。网关按[关联标识隔离范围](#关联标识隔离范围)映射线程和会话标识，管理上游 MCP 会话并生成 `params._meta._codex_apps`。客户端无需填写这个字段。

文件接口默认不添加 `User-Agent`、`originator` 和 `version`。MCP 默认使用画像的 `originator` 和 `codex-mcp-client/<Core 版本>`，握手沿用该版本，不另加 `version` 头。
选择[透传模式](#provider-客户端身份)时，三个接口都保留客户端已有的身份头。上游要求填写表单或打开链接确认时，网关回复 `cancel`。

创建文件时按[账号亲和与换号](#账号亲和与换号)选号。确认上传和调用工具时重新检查创建 Key、原账号权限和 OAuth 身份。
归属写入 Redis，共享同一命名空间的网关实例都能处理后续请求。每次准入按 `sessionAffinityTtlHours` 续期。归属过期或丢失后需重新上传。
网关只保存下载地址的 SHA-256 摘要，不保存签名地址或视频。
归属无效、文件尚未确认或下载地址不匹配返回 `400 video_file_unavailable`。
指定其他连接器、未开放的工具或缺少必要的文件引用时返回 `400 invalid_video_request`。其他业务参数由上游校验。

### Sound 声音生成

用 Client Key 向 `/v1/openai/backend-api/ps/mcp` 发送 JSON-RPC 请求。握手和工具发现与[视频工具](#视频直传与读取)共用。
仅设置 Codex 的模型地址不会自动发现 Sound，接入方式见[配置 MCP 服务](../deploy/README.md#sound-和视频工具)。

[分组允许 Sound](#分组功能权限) 时，`tools/list` 在混合账号池优先选择可用的付费 OAuth 账号。Sound 只使用网关已识别的非 Free 套餐，实际权限和额度由上游决定。
套餐未知、缺失或为 Free 时不展示 Sound 工具。上游 API Key 账号不能承接这些请求。

| 工具 | 允许的操作 |
| --- | --- |
| `sound.generate_audio` | 按描述和时长生成声音 |
| `sound.get_audio_result` | 用 `task_id` 查询当前 Client Key 创建的任务 |
| `sound.extend_audio` | 提交已确认的 `source_state` 或公共 `voice_id`，二选一 |
| `sound.list_voices` | 必须显式传入 `{"source":"voicecaster"}`，只读公共音色库 |
| `sound.get_voice` | 查询公共音色，网关在同一上游会话中核对 `voice_id` |

生成一秒雨声的请求示例

```json
{
  "jsonrpc": "2.0", "id": 3, "method": "tools/call",
  "params": {
    "name": "sound.generate_audio",
    "arguments": {"caption": {"description": "Light rain on a window"}, "seconds": 1}
  }
}
```

生成和续写会消耗上游额度，内容可能保存在上游账号历史中。网关不开放生成历史、私人音色库或创建音色。
完成时可从 `result.content` 的 `resource_link` 读取 WAV 和配套的 `.dat` 文件。下载地址在各自的 `_meta["openai/downloadUrl"]`，
含临时授权，不要记录或转发给其他用户。续写回执可能另有拼接说明，按说明判断是否只返回新增片段。

任务 ID 可以来自结构化回执、JSON 文本中的 `task_id`，或资源链接附带的独立 `Task ID: …` 文本块。
后续查询或携带 `retry_task_id` 的恢复请求须使用创建任务的 Client Key 和原 OAuth 账号。
任务和上传文件的归属共用[会话亲和时长](#账号亲和与换号) `sessionAffinityTtlHours`。修改设置后，各条记录在下次成功准入时按新值续期。
归属缺失、过期或不匹配时拒绝访问，不能凭其他来源的任务 ID 找回。续期不会延长上游签名下载地址的有效期。

使用状态文件续写时，按[直传步骤](#视频直传与读取)上传 `.dat` 文件。创建时填写 `codex_connector_id=connector_openai_audiogen` 和
`codex_action_name=extend_audio`，在 `source_state` 里传入确认后的 `file_id` 和 `download_url`。
以音色续写时也会先核对公共目录。参数冲突、任务归属无效或音色不在公共目录时分别返回
`400 invalid_sound_request`、`400 sound_task_unavailable` 或 `400 sound_voice_unavailable`。

### 语音听写

`POST /v1/audio/transcriptions` 使用数据面 Client Key 鉴权。网关从[允许听写的分组](#分组功能权限)中选择 ChatGPT OAuth 账号，按账号代理配置向 `POST /backend-api/transcribe` 发送一次听写请求。
上游 API Key 账号不参与选号。网关不排除 Free 和未知套餐，实际资格与额度由上游决定。听写独立于 Live 通话和 Sound 声音生成，保留请求记录，不按 Token、次数或音频时长计费

请求须带一个包含 `boundary` 的 `multipart/form-data` Content-Type，正文不能为空，否则返回 `400`。网关原样转发整个表单，包括音频、文件名、字段顺序和重复字段。`file`、`language`、`model`、`prompt` 和扩展字段的校验及支持情况由上游决定。`model` 不参与网关的模型映射、模型限制或计费。请避免在文件名和表单字段中包含不必要的私密信息

网关收齐上游成功响应后，保留原始正文和 `Content-Type`。JSON 除 `text` 外还可能包含录音资源引用 `asset_pointer`、`asset_ttl`、`asset_format` 和会话元数据。`response_format=text` 和 `stream=true` 均随表单转发，上游仍可能返回普通 JSON。网关不提取纯文本或生成 SSE 事件

网关在鉴权和听写权限检查后按需读取表单，通常边接收边上传。命中需要完整正文的 `request`、`attempt` 或 `outbound` 中间件时，网关在内存中缓冲整个表单。听写转发不创建临时文件。若启用[入口请求转储](../deploy/README.md#日志与保留窗口)，转储可能包含录音和其他表单字段

整个表单受[请求解压上限](#请求解压上限)约束，默认 64 MiB。超限返回 `413 request_too_large`。分块上传按实际字节计数。若上传途中超限或读取失败，上游可能已收到部分内容，网关中止上传且不自动重放

听写沿用[客户端画像](#provider-客户端身份)和[请求头与身份](#请求头与身份)规则。Desktop 按普通录音上传发送 `originator`，省略会话听写的 WebView、设备和桌面版本头。浏览器身份与[账号辅助请求](#codex-账号辅助请求)共用同一套规则。CLI 使用账号接口的 User-Agent，不附加模型请求的 `originator` 或 `version`。自定义画像保留完整 User-Agent。透传画像保留客户端的 User-Agent、`originator` 和 `version`。所有画像均过滤下游的 `sec-ch-ua*` 浏览器环境头

下游凭据、设备标识和 Desktop 宿主认证指令不转给上游。听写的 `x-openai-fedramp` 仅由选中账号的凭据决定。隐私规则仅处理请求头和头内的轮次元数据，JSON 正文规则不处理音频

### Codex Live 语音通话

语音通话复用数据面 Client Key 鉴权，并按该 Key 的账号分组选路。通话引导是一次性请求，走与其他
`/v1/*` 数据面请求相同的调度、准入与请求记录；通话建立后的 sideband 与 hangup 使用引导时选中的
账号（call id 与账号、创建 Key 绑定），音频流不经过网关。

| 路由 | 说明 |
| --- | --- |
| `POST /v1/live` | WebRTC SDP 引导；`POST /v1/realtime` 与 `POST /v1/realtime/calls` 为同一处理的别名，成功响应的 `Location` 会改写为 `/v1/realtime/calls/{call_id}` |
| `GET /v1/live/{call_id}` | 通话 sideband WebSocket，双向透传事件帧 |
| `GET /v1/realtime/calls/{call_id}` | 同上的 realtime 路径形态 |
| `GET /v1/realtime?call_id=…` | 同上的查询参数形态 |
| `POST /v1/realtime/calls/{call_id}/hangup` | 用钉住账号转发挂断，成功后解除绑定 |

引导请求接受三种入口形态并统一为上游要求的 `{"sdp": …, "session"?: …}` JSON：JSON 保留原有字段、
`application/sdp` / `text/plain` 包装为 `sdp` 字段、`multipart/form-data` 取 `sdp` 与 `session` 两个部分。
`session.model` 或顶层 `model` 中的 `gpt-realtime` 系模型名归一为 `gpt-live-1-codex`，其余模型原样透传；
模型字段缺失时按默认语音模型参与检查。归一后的模型参与账号模型权限检查：账号范围整体禁止该模型时
引导请求按路由错误拒绝，被禁账号不会服务语音通话

引导、sideband 与 hangup 的业务扩展头默认透传；认证、账号身份、下游环境与传输头遵守
[请求头与身份](#请求头与身份)边界。`X-Session-Id`、`Voice-Session-Id` 是 Live 业务会话标识，原样透传。
`Session-Id`、`Thread-Id` 等已识别追踪标识按选中账号的安装身份稳定映射，同账号各阶段保持一致，
换账号使用不同标识，客户端 trace 原样透传。创建请求可由 attempt 插件改写本次构造身份，后续 sideband / hangup 仍使用钉住账号的身份。
Live 不继承 Responses 的路由提示与续接状态；turn metadata 中的原账号绑定信息清理后保留其他字段。
真实 call ID 保留用于钉住账号访问通话。HTTP 业务头保留原始多值字节，sideband 握手沿用 WebSocket 可编码的头值

引导与 hangup 的成功响应透传上游状态码、普通业务响应头和 `Content-Type`，剥离认证、账号身份、Cookie
及传输字段；正文按字节透传。sideband 中继不做协议解释：Text/Binary 帧双向透传，
Ping 由网关本地应答，关闭帧保留原关闭码，异常中断投影为正常关闭。同一 call id 只允许一条 sideband，重复加入返回 `409`；
非创建该通话的 Client Key 访问 sideband 或 hangup 返回 `403`；call id 未知或已过期返回 `404`。
hangup 不受 sideband 占用限制，通话中可随时挂断；挂断与 sideband 都走钉住账号的出口代理。

通话使用引导时解析的 Client Key 画像，sideband、重连和 hangup 复用同一画像；画像配置更新只影响新通话。
后续连接与挂断读取钉住账号当前有效的凭据和代理配置

通话引导遵循[账号亲和与换号](#账号亲和与换号)。通话归属写入 Redis，连接期间持续续期，正常断开后按本次连接的 `sessionAffinityTtlHours` 重新计时。
只要归属和上游通话仍有效，客户端可向共享该 Redis 命名空间的任一网关实例重连或挂断。挂断成功或上游报告通话不存在时解除绑定。

sideband 在实例间独占，网关每 10 秒续租一次，续租失败会关闭连接。上游正常关闭时，网关先释放占用，再向客户端转发关闭帧。
实例异常退出后，客户端可能需要等待最长 30 秒才能重新加入。

限制：

- 引导只选择未明确标记为 Free 的 OAuth 账号，套餐缺失或未知时不推断为 Free；API Key 类账号不在语音调度范围
- 引导与每次 sideband 连接均检查 [Live 分组权限](#分组功能权限)。引导按当前账号范围、模型政策、额度与冷却状态选取账号
- sideband 固定使用创建通话的账号，每次连接重新检查当前授权范围、模型政策与账号启用状态，失权时返回 `403`，不会切换账号
- 已连接的 sideband 不随权限变更自动断开；仍有效的创建方 Client Key 可调用 hangup 结束通话
- 标准实时 WebSocket（`GET /v1/realtime?model=…`）、realtime client secrets、legacy sessions、
  transcription/translation 会话与 SIP 控制返回 `501 realtime_capability_not_supported`。

## 4. 浏览器认证

### 统一登录与会话

`/api/auth/*` 共用登录。`mode` 只选验证方式，身份和绑定 ID 由后端核定。业务使用 HttpOnly Cookie `cpr_session`，管理员另有仅发往 `/api/auth` 的 HttpOnly Cookie `cpr_refresh`。原始 Key 不入 URL 或浏览器持久存储。[Key 会话](#key-用量与客户端配置)只读绑定 Key 的数据

| 方法 | 路由 | 请求 | 说明 |
| --- | --- | --- | --- |
| `POST` | `/api/auth/login` | `{ mode: "admin", username?, password }` 或 `{ mode: "key", apiKey }` | 验证凭据、创建会话；成功后撤销请求携带的旧会话 |
| `GET` | `/api/auth/status` | 无 | 只读校验 Cookie 对应身份，返回 `{ authenticated, session }` |
| `POST` | `/api/auth/refresh` | 无 | 使用管理员续期 Cookie 恢复访问凭据；返回同 status 的结构并同步 Cookie，Key 会话保持原期限 |
| `POST` | `/api/auth/logout` | 无 | 删除当前会话并清除 Cookie，成功返回 204。存储失败返回 503，不假装退出成功 |
| `POST` | `/api/auth/password` | `{ currentPassword, newPassword }` | 仅管理员会话可用；验证当前密码后修改密码，撤销全部管理员会话并清除当前 Cookie |

登录返回 `{ role: "admin" | "key", expiresAt }`；status 和 refresh 已登录时的 `session` 使用同一结构，
未登录时为 `{ authenticated: false, session: null }`。`role` 由服务端已验证身份推导，不接受客户端声明。
不返回凭据或绑定 ID

修改密码要求新密码至少 12 个字符、最多 1024 字节，不能包含控制字符、使用常见弱口令或与当前密码相同。
成功返回 204，需要重新登录；当前密码错误或新密码不合法返回 400，并保留原会话。
并发修改中只有旧密码哈希仍匹配的请求可以提交，冲突返回 409；密码更新与安全审计在同一事务提交。
该入口共用登录尝试限流，超限返回 429。普通设置变更和管理员 API Key 变更不撤销密码登录会话，密钥身份会话也不受改密影响

服务端保存会话。两种 Cookie 均为 `HttpOnly; SameSite=Lax`，`Max-Age` / `Expires` 对齐[各自期限](../deploy/README.md#手动安装)，`Secure` 依 [Origin](#管理接口) 设置。访问用 `Path=/`，续期用 `Path=/api/auth`，后者不能访问业务接口

| 场景 | 结果 |
| --- | --- |
| 业务请求或状态轮询 | 不续期 |
| 管理员 refresh | 访问凭据未过期则凭据和期限不变。已过期则轮换两种凭据，重算不活动期限，不超过登录时确定的最长有效期 |
| 重用上一代续期凭据 | 轮换后 30 秒内返回同组新凭据。超窗再用已识别的上一代则撤销会话 |
| 续期过期或会话已撤销 | 返回未认证，不重建或写 Cookie。依赖故障返回 503 |
| 退出 | 仅带续期 Cookie 也可退出，清除两种 Cookie |
| Key 登录 | 清除续期 Cookie，会话期限固定 |

每次恢复密钥会话时重新确认 Key 存在且启用；停用或删除后会话失效，重新启用不会恢复已撤销会话。
密钥校验依赖不可用时返回 503。预算耗尽不妨碍登录

密钥会话访问管理接口返回 403，不清除仍然有效的会话。
浏览器会话不能替代 `/v1/*` 的 Client Key，Client Key 也不能替代浏览器会话

所有 `/api/auth/*` 响应带 `Cache-Control: no-store`；未知路径和错误 method 返回 JSON，不落入 SPA。
两种登录共享来源桶和全局桶，分别为每 60 秒 10 次 / 200 次；来源取连接 IP，不信任任意转发头。
拒绝时返回 HTTP 429、`/problems/auth/login-rate-limited` 和 `Retry-After`

认证错误共用 `/problems/auth/session-required`（会话失效）、`/problems/auth/invalid-credentials`（凭据错误）和 `/problems/auth/forbidden`（权限不足）。
`/problems/auth/invalid-credentials` 和 `/problems/auth/forbidden` 不触发会话恢复，网络或依赖故障不清除身份；浏览器的统一恢复与请求重放职责见[登录与查询身份](architecture.md#登录与查询身份)

### Key 用量与客户端配置

以下接口仅接受 Key 身份的 `cpr_session`，不接受 Bearer Key 或管理 API Key。管理员会话返回 `/problems/auth/forbidden`；
缺失、失效或已停用的 Key 会话返回 `/problems/auth/session-required`。所有响应带 `Cache-Control: no-store`，未知路径和错误方法返回 JSON

| 方法 | 路由 | 查询 | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/key-usage/overview` | `period?`、`asOf?` 或 `startTime?`、`endTime?`，另含 `model?` | 用量汇总、趋势、额度概览和锚点所在日期的健康时间线 |
| `GET` | `/api/key-usage/records` | 同上，另含 `kind?`、`currentPage?`、`pageSize?` | 当前 Key 的请求记录 |
| `GET` | `/api/key-usage/config` | 无 | 当前 Key 的客户端配置凭据 |
| `GET` | `/api/key-usage/version` | 无 | 当前版本号和提交号 |

汇总、趋势、健康时间线和请求记录只含当前 Key 的[内置平台用量](#用量查询范围)。预算按内置与插件平台的消费合计，不能用页面统计推算余额。持有明文 Key 的客户端可通过 [`/v1/usage`](#api-key-额度查询) 查询已结算金额和余额

用量查询支持[页面时间合同](#页面时间合同)，默认 `period=today`，一次最多 31 天。模型按字面量包含匹配，区分大小写，通配符按普通字符处理
不接受 Key ID、账号、Provider 等范围参数或其他未知字段。页码默认 1，每页默认 20，允许 1–100 条；
`kind` 为 `success`（默认）、`error` 或 `all`，沿用使用统计的请求结果筛选：错误包括失败和未完成请求，
全部还包括取消与进行中的请求；一次请求只占一条记录。分页响应为 `{ items, currentPage, pageSize, total }`

overview 返回 `asOf`、`asOfDisplay`、`startTime`、`endTime`、`key`、`summary`、`trend`、`healthTimeline`。
`key` 包含名称、掩码前缀、并发、RPM 和[日周额度窗口](#额度窗口与手动重置)。额度不受日志日期或模型筛选影响。
健康时间线沿用管理端的自然日分桶与可用性语义，以 `asOf` 为锚点，不受所选周期长度和模型筛选影响

汇总和趋势返回请求数、输入、输出、缓存读写、推理、总 Tokens 与 USD 成本；输入已包含缓存读写，
推理为输出的明细，不得把缓存或推理重复计入总消耗。趋势另含 `time` 与 `bucketSeconds`。
`costUsd` 为十进制字符串或 null；`costIncomplete` 表示部分请求计费不完整，不能把已知费用当作完整总费用。
没有请求或只有免费输入计数时，`costUsd` 为 `"0"`，`costIncomplete` 为 `false`。缺少定价且没有已知费用时，`costUsd` 为 null

日志只返回时间、公开请求模型、推理强度与预设、接口、上下游传输方式、当前请求的 IP / User-Agent、
Token 明细、费用明细、用时/首字与状态。Token 和费用复用现有展示合同；延迟仅包含当前请求的首事件、
首推理、首文本、总耗时与上游性能指标，口径见[记录范围与统计口径](#记录范围与统计口径)，不含账号容量或调度诊断。
`status` 为 `success`、`error`、`incomplete`、`cancelled`、`running` 或 `unknown`，`statusCode` 只返回已记录的客户端状态码。
各结果均保留已采集的 Token/费用明细，缺失时为 null。不返回账号资料、Key ID、上游模型或请求标识、原始错误正文或诊断内容

version 返回 `{ version, gitSha }`，不接受查询参数，不包含部署模式、更新状态或内部诊断

config 返回 `{ name, plaintextKey }`，仅读取服务端会话绑定的当前 Key，不接受任何查询参数。
这是显式读取敏感凭据的入口，明文不进入用量响应；客户端应仅在需要配置凭据时调用，并避免持久化到浏览器

## 5. 账号

| 任务 | 入口 |
| --- | --- |
| 接入账号 | [导入格式](#账号导入格式) · [API Key](#api-key-账号) · [批量导入 AT 与 RT](#批量导入-at-与-rt) · [后台任务](#后台导入任务) · [OAuth](#oauth-授权与重新授权) |
| 查询与调度 | [列表与详情](#查询与账号字段) · [每日排班](#每日排班) · [模型限制](#账号模型限制) · [并发容量](#并发容量与明细) |
| 排查连接 | [连接设置](#编辑账号连接) · [代理](#独立代理管理--managed-proxies) · [连接测试](#账号连接测试-sse) · [互联快照](#上游互联快照) |
| 核对用量与状态 | [用量窗口](#账号用量窗口) · [额度与预热](#额度桶与预热) · [恢复条件](#额度刷新与恢复条件) · [预测](#周月额度预测) · [个人信息](#账号个人信息) · [重置卡](#主动额度重置卡) |

各平台通过同一组账号路由操作，`provider` 使用 Provider ID，
内置值为 `openai`、`xai`、`antigravity`；操作可用性由平台实现与账号认证类型决定

| 方法 | 路由 | 主要 query/body | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/accounts` | `page`、`pageSize`、`provider`、`groupId`、`search`、`status`、排序字段 | 分页查询账号与汇总 |
| `GET` | `/api/admin/accounts/concurrency` | `accountId`、`page=1`、`pageSize=20` | 查询账号当前并发占用；每页最多 100 条 |
| `GET` | `/api/admin/accounts/detail` | `accountId` | 查询账号详情、额度和本地用量 |
| `GET` | `/api/admin/accounts/export` | `accountIds`、`confirm=export_sensitive_accounts` | 显式导出最多 200 个账号的敏感 Provider 文档 |
| `POST` | `/api/admin/accounts/import` | `{ provider, data, settings?, outboundProxyId? }` | 导入或按上游身份更新账号，可同时应用调度、分组设置与默认代理 |
| `POST` | `/api/admin/accounts/import-tasks` | `{ submissionId, items: [{ provider, data, settings?, outboundProxyId? }] }` | 接受后台导入，返回 HTTP 202 和任务摘要 |
| `GET` | `/api/admin/accounts/import-tasks` | 无 | 当前管理员仍保留的任务，按创建时间倒序 |
| `GET` | `/api/admin/accounts/import-tasks/detail` | `taskId` | 任务摘要和逐条结果，不含原始凭据 |
| `POST` | `/api/admin/accounts/import-tasks/stop` | `{ taskId }` | 跳过未开始的条目，已开始的条目继续完成 |
| `POST` | `/api/admin/accounts/refresh` | `{ accountId }` | 手工刷新 OAuth credential（`idToken` / `accessToken` / `refreshToken`），不刷新额度 |
| `POST` | `/api/admin/accounts/recover` | `{ accountId }` | 停用账号只启用调度；已启用账号强制清除本地错误/额度/cooldown 事实，不访问上游 |
| `POST` | `/api/admin/accounts/update` | `{ accountId, enabled, concurrencyLimit, weight, groupIds, rpmLimit?, name?, notes?, modelAccess?, outboundProxyId?, connection? }` | 一次更新账号设置；`connection` 支持 Codex OAuth 的传输方式及 API Key 连接配置，见下文 |
| `POST` | `/api/admin/accounts/batch-update` | `{ accountIds, enabled?, concurrencyLimit?, rpmLimit?, weight?, groupIds?, modelAccess?, outboundProxyId? }` | 一次事务更新 1 至 1000 个不同账号，仅修改提供的字段，至少提供一项修改 |
| `POST` | `/api/admin/accounts/delete` | `[{ provider, accountId }]`，1–200 个不同账号 | 按平台首次出现的顺序分组，每个平台一次事务。首个失败的平台之后的组标记为 `skipped`，按原输入顺序返回[逐项结果](#批量添加测试与删除)，成功项为 `{ configRevision }` |
| `GET` | `/api/admin/accounts/quota` | `accountId` | 读取当前额度，不强制访问上游；Provider 未提供额度能力时返回空额度投影 |
| `GET` | `/api/admin/accounts/quota-forecast` | `accountId` | 按需读取周/月容量预测、源窗口剩余估算与采样依据，不刷新上游额度 |
| `POST` | `/api/admin/accounts/quota/refresh` | `{ accountId }` | 按账号来源刷新原生或互联额度，同时同步额度所属状态 |
| `GET` | `/api/admin/accounts/subscription` | `accountId`，可选 `expectedProxyId` | 仅查询当前订阅及付款状态，不查询个人资料 |
| `GET` | `/api/admin/accounts/personal-info` | `accountId` | 按需汇聚 Provider 上游个人资料、累计活动与订阅信息，不更新额度或 credential |
| `GET` | `/api/admin/accounts/devices` | `accountId` | 点击后查询登录设备，仅支持声明 `devices` 能力的账号 |
| `POST` | `/api/admin/accounts/devices/sign-out` | `{ accountId, version, scope, deviceId?, confirmed? }` | 登出单台或全部设备，全部登出必须确认 |
| `GET` | `/api/admin/accounts/profile-avatar` | `accountId`、可选 `version` | 返回头像字节流，支持私有缓存 1 小时；`version` 仅区分浏览器缓存 |
| `GET` | `/api/admin/accounts/reset-credits` | `accountId` | 查询支持该能力的 Provider 重置卡，不读取本地库存 |
| `POST` | `/api/admin/accounts/reset-credits` | `{ accountId, creditId?, redeemRequestId }` | 使用 UUIDv4 幂等键消费一张 Provider 重置卡 |
| `GET` | `/api/admin/accounts/reset-credits/automation` | `accountId` | 读取自动使用开关与本地计划，不查询上游 |
| `POST` | `/api/admin/accounts/reset-credits/automation` | `{ accountId, enabled }` | 设置账号自动使用开关，默认关闭 |
| `GET` | `/api/admin/accounts/models` | `accountId` | 优先读取 Provider 模型目录缓存，缺失时有限实时拉取；返回 `{ models, observedAt, observedAtDisplay }` |
| `GET` | `/api/admin/accounts/models/catalog` | `accountId` | 读取指定账号的完整 Codex 原生模型目录，返回 `{ modelCount, observedAt, catalog }` |
| `POST` | `/api/admin/accounts/models/refresh` | `{ accountId }` | 强制拉取最新模型并覆盖缓存，响应结构与模型目录查询相同 |
| `GET` | `/api/admin/accounts/connection-test` | `accountId`、`modelId` | 通过 SSE 返回实时连接测试事件，不作为业务 Responses 用量记录 |
| `POST` | `/api/admin/accounts/oauth/start` | `{ provider, name, accountId?, outboundProxyId? }` | 为支持登录的 Provider 创建 flow；`accountId` 表示重新授权 |
| `POST` | `/api/admin/accounts/oauth/complete` | `{ provider, flowId, callbackUrl, settings? }` | 消费 OAuth callback；首次授权可附带账号设置，重新授权保留原设置 |

### 每日排班

排班目录和覆盖人数只统计内置账号。分组班次只对组内的内置账号生效，插件账号的分组授权不受班次影响。预览草稿或保存班次时，若 `set` 目标包含插件账号，接口返回 HTTP 409，整批更改不生效

账号列表的 `items[].scheduleDuty` 取自当前生效的排班。个人或所在分组有班次覆盖当前时间时为 `onDuty`，休班为 `offDuty`，当天消耗的周额度达到排班阈值时为 `quotaReached`。未加入排班、排班停用或运行快照不可用时省略该字段

`POST /api/admin/accounts/schedules/query` 分页读取排班表（`scope: "roster"`）或可选账号、分组（`"account"`、`"group"`）。`page` 从 1 开始，`pageSize` 为 1–100，可传 `search`、`groupId` 筛选。返回当前页 `items`、匹配总数 `total`、配置版本和策略，首次查询还返回筛选用的分组目录

后续查询携带首次返回的 `revision`，可同时传入未保存的 `targets` 和 `clear`。匹配总数、分页成员和汇总按应用草稿后的班表计算，`items[].shifts` 返回该目标已保存的班次，供编辑器与本地草稿合并。草稿中要设置的账号或分组已删除时返回 HTTP 409

传入 `includeSummary: true` 时，接口按部署时区的当前分钟统计，并返回 `clock`（采样时刻的 Unix 毫秒数、当地分钟数及采样有效时长，单位为毫秒），遇到时区偏移变更时重新采样。也可用 `summaryMinute` 指定当地分钟。全天各时段的在班数按匹配目标覆盖的账号统计，个人与所属分组的时段取并集，同一账号只计一次

`summary.available` 统计全池中未加入排班或当前在班的账号，仅反映班表覆盖，独立于排班启停、周额度、账号健康和并发限制。`editing` 提供当前页以外的固定覆盖，并按受当前页相同目标影响且固定时段相同的账号聚合人数，供编辑器在本地预览时段调整

`POST /api/admin/accounts/schedules/update` 接受读取时的 `revision`、`targets` 和可选的 `policy`，在一个事务中保存并返回新版本。传入 `clear: true` 会先清空全部目标，再应用本次目标更改。版本过期返回 HTTP 409，重新读取后再提交

- 每个目标包含 `kind`（`account` 或 `group`）、`id` 和 `action`。`{"set":[]}` 加入空班表，`{"set":[...]}` 替换该目标的班次，`"remove"` 移出班表
- 班次包含 UUID `id` 和部署时区的分钟数 `start`、`end`（0–1439）。每天重复，含开始、不含结束，结束早于开始表示跨夜，两者相等表示全天。同一目标的时段不得重叠
- 提交全局 `policy` 时须包含全部四项。初始值为 `{"enabled":true,"offShiftSession":"keep","earlyFinish":false,"limitPercent":80}`。`offShiftSession` 可选 `rebind` 或 `keep`，`limitPercent` 取值 1–100。排班资格与旧会话处理见[智能调度](architecture.md#智能调度)

启用 `earlyFinish` 后，`limitPercent` 表示每天可消耗的周额度比例。任一账号级周窗口当天的消耗达到阈值就停接新会话。每天按部署时区在零点重新计算，未用完的部分不结转，同一天的多个班次共用该比例。设为 25% 时，昨天结束时周额度已用 10%，今天用到 35% 就提前下班

按相邻两次有效读数的增量计入后一次观测所在日。首次观测以当前比例为起点，能确认窗口在当天开始时从零算起。当天周额度重置后，已消耗的部分仍计入当天用量。无周额度读数的账号仍按班次调度，模型专属额度不参与判断

OpenAI 账号周额度提前重置后，若响应头或流内事件报告的同一周窗口重置时间比已知值早超过 1 分钟，网关忽略这次通用桶更新，保留当前额度和当日累计。该响应中的独立具名桶仍可更新

旧会话沿用原账号时仍计入消耗。[额度桶上限](#额度桶与预热)独立生效，跨天不会解除账号暂停

### 查询与账号字段

账号列表支持以下稳定值：

- `provider`: `openai`、`xai` 或 `antigravity`，省略或空值表示不过滤
- `groupId`: 分组 ID、`ungrouped`，或省略以不过滤
- `status`: `normal`、`quota_paused`、`quota_exhausted`、`rate_limited`、`disabled`、`error`
- `sortBy`: `name`（显示名称，缺失时依次使用邮箱、上游账号 ID、本地 ID）、`outboundProxy`、`status`、`planType`、`usage`、`groups`、`lastUsedAt`、`expiresAt`
- `sortDirection`: `asc`、`desc`

账号列表的 `search` 仅按字面量包含匹配名称和邮箱，不区分大小写；`%`、`_` 和 `\` 按普通字符处理

列表先排序再分页。省略排序参数时按账号在本地的创建时间（`addedAt`）、本地 ID 依次升序排列

`sortBy` 和 `sortDirection` 须同时提供或同时省略。多列排序时分别用逗号分隔字段与方向，两者逐项对应，字段不可重复。单独提供一项、列数不一致、字段重复、空项或无效值均返回 HTTP 422。缺少参数时错误指向缺少的字段，列数不一致时指向 `/sortDirection`

例如 `sortBy=status,planType,usage&sortDirection=asc,desc,desc` 先按状态升序，同状态按套餐降序，同套餐再按用量降序。排序只影响列表展示，不改变账号调度优先级

- `outboundProxy` 按绑定的代理名称排序，忽略大小写，包含已禁用的代理。未绑定代理的账号升序排最前，降序排最后
- `status` 升序依次为正常、限流、配额耗尽、配额暂停、异常、已停用
- `planType` 按[套餐展示名](#名称备注与套餐)排序，API Key 账号按 `API` 归组
- `groups` 忽略大小写，先将每个账号的分组名称按升序排列，再逐项比较。未分组账号在升序时排最前，降序时排最后
- `usage` 按用量保留期内的累计 Token 排序，`lastUsedAt` 按同一范围内的最近使用时间排序。列表显示的用量按各账号的[用量窗口](#账号用量窗口)统计，显示值可能与排序顺序不同

所有指定列均相同时，若末列为 `planType` 或 `groups`，先比较创建时间，再比较本地 ID。其他末列直接比较本地 ID。以上比较沿用末列方向

#### 账号用量窗口

账号列表和详情的 `usage` 按账号类型确定统计范围。Token、费用和模型用量使用同一窗口

| 账号 | `usage.windowKind` | 统计范围 |
| --- | --- | --- |
| 未识别为 CPR 互联的 OpenAI API Key | `general` | 账号创建后仍保留的本地请求。清理请求记录会影响累计范围，这个值不代表上游余额 |
| CPR 互联 | `daily`、`weekly` 或 `quota`（其他周期） | 上游 Key 提供的最长消费窗口。窗口未开启或缺少重置边界时显示无数据，不使用累计用量或池内其他账号的周期 |
| 有整号额度窗口的 OAuth | `weekly` 或 `monthly` | 优先使用周窗口，其次为月窗口。模型分组额度不代表整号额度 |
| 无整号额度窗口的 OAuth | Antigravity 为 `recent_week`，其他 Provider 默认为 `daily` | Antigravity 按部署时区汇总今天及前 6 天，其他 Provider 默认统计过去 24 小时。缺少上游额度快照时仍可展示本地统计 |

互联和 OAuth 额度窗口的默认查询区间为 `[resetAt - windowSeconds, resetAt)`，以实际重置时间为准。本机请求按完成时间归入额度窗口：窗口开始前发起、窗口内完成的请求计入当前窗口，恰好在窗口结束时完成的请求计入下一窗口，避免首笔请求因上游激活窗口而漏计。外部汇入用量沿用来源提供的时间。刷新后重置时间提前时按新边界聚合。[Antigravity 分组窗口](#antigravity-oauth)还会根据已观测到的重置点缩短查询区间。账号请求小时图独立展示最近 24 个 UTC 小时桶

账号列表展示额度桶时，Token 取自使用率对应窗口的 `localUsage`。使用率均未知时取第一个窗口。账号列表只在 Token 用量大于零时显示数值和单位

金额保留完整精度。USD 展示值小于 1 美元时最多保留四位小数，其余最多保留两位。额度百分比最多保留一位小数，零值显示 `0%`。两者均不补尾零

账号模型用量的 `successRate` 按同一账号、模型和用量窗口内的[服务成功率](#成功率与错误归类)计算，
范围为 0–100，无有效样本时为 `null`，`successRateDisplay` 显示 `—`

`requestCount`、Token、费用及 `lastUsedAt` 只统计完整交付的成功推理响应；
仅有失败记录的模型也返回统计行，没有成功用量时 `lastUsedAt` 为 `null`

#### 并发容量与明细

账号列表和详情的 `rpmLimit` 返回账号单独设置的每分钟请求上限。`null` 表示继承[默认账号 RPM](#并发与排队)，`0` 表示不限

账号视图的 `capacity` 返回查询时的普通并发容量：`usedSlots` 不含独立审批池和排队请求，
读取运行态失败时为 `null`。`totalSlots` 是按[并发与排队](#并发与排队)取值的部署上限，`null` 表示不限。上游独立执行其密钥限制

并发明细返回 `accountId`、`entries`、`total`、`page`、`pageSize` 和 `observedAt`，只统计普通并发池。等待数见[实时队列](#实时队列)。每条明细包含 `leaseId`、`requestId`、`clientKeyId`、`clientKeyName`、`model`（入口请求模型）、`clientIp`、`startedAt`、`startedAtDisplay` 和 `occupiedMs`。占用时长从取得账号租约开始，不包含排队；缺少入口事实时相应字段为 `null`，租约仍计入总数

账号并发明细接受[管理鉴权](#管理接口)，账号不存在返回 404；`page` 从 1 开始，`pageSize` 为 1–100，偏移不能超过 `u32` 范围。结果是查询时的实时快照，按租约有效期排列，续期和请求完成可能改变跨页位置；接口禁止缓存，不提供历史记录

#### 模型目录查询与导出

账号列表和详情的 `daybreak` 仅汇总账号已确认的档位，例如 `["blue","red"]`。账号名旁的小旗表示至少有一个模型支持该档位

查询和刷新账号模型目录时，`models[].daybreak` 只列出对应模型的档位。未确认档位时省略该字段。管理端在上游目录的模型名旁显示对应旗子，勾选白名单或黑名单不改变上游资格

资格取自账号最近成功同步的原生目录中每个模型的 `available_access_programs.cyber`。Blue 和 Red 独立判断，`daybreak_availability`、套餐名和模型白名单均不能授予档位。列表和推理不额外查询上游，可通过 `POST /api/admin/accounts/models/refresh` 刷新指定账号的目录

代理暂停账号活动期间，查询和导出只读取本地数据。OpenAI 和 Antigravity 账号可以读取与当前凭据版本、套餐匹配的已存目录。需要向上游补拉或手动刷新的请求返回 HTTP 409。读取本地目录不会恢复账号的调度资格。

模型目录导出保留上游原生模型对象和能力字段，不包含账号凭据；不支持 Codex 原生目录的账号不能导出。
响应中的 `catalog` 可直接保存为 JSON 文件，用于 Codex 的 `model_catalog_json` 配置。
账号设置保存不等待上游模型目录刷新完成

模型目录查询和刷新响应中的 `observedAt` 表示 Provider 最近一次成功获取目录的时间，`observedAtDisplay` 按部署时区格式化；Provider 未提供观察时间时分别返回 `null` 和 `—`

`models` 只表示上游目录返回了这些模型 ID，不表示 Responses、Chat Completions、Embeddings 等所有端点均已验证可用。
连接测试仅验证所选模型在 Provider 测试路径上的请求，其他端点需通过对应请求确认；目录观察时间不改变路由或账号能力判断

#### 限流与错误保护

账号限流详情在 `quota` 中返回：`rateLimitReason` 为 `upstream_rate_limit`（上游临时限流）、
`error_protection`（自定义错误规则触发保护）或 `null`。`recoveryProbeRequired` 表示解除冻结是否需要成功探测；
此时 `rateLimitedUntil` 是最早探测时间，到期后仍保持 `rate_limited`，直到探测成功或手动恢复。
未要求探测时，该字段表示冷却结束时间。`protectionRules` 返回触发时的规则快照 `[{ id, name }]`，
没有保护原因时为空数组，修改或删除当前规则不改写此快照。错误保护与上游限流独立恢复，解除保护不保证其他限制已经解除

每项 `quota.modelRateLimits` 包含上游 `model`、冷却结束时间 `until`（RFC 3339）和部署时区下的 `untilDisplay`。
模型限流或模型组额度拒绝生效时，账号列表、状态筛选和统计归入 `rate_limited`，停用、凭据错误和整号额度耗尽仍优先显示。仅模型或模型组受限时，整账号的 `rateLimitedUntil` 与 `rateLimitReason` 保持 `null`。
管理端「限流中」详情按模型显示冷却剩余秒数，按模型组显示预计恢复时间。模型不受支持时不显示限流。该汇总状态不阻断其他模型

#### 额度桶与预热

OpenAI 和 Antigravity 的 OAuth 账号支持额度桶设置，`capabilities.quotaSettingsSupported` 为真。通过 `POST /api/admin/accounts/batch-update`
提交 `{"accountIds":["acct_1"],"quotaSettings":{"codex:18000s":{"limitPercent":99,"warmup":null},"codex:604800s":{"limitPercent":95,"warmup":{"model":"gpt-5.5"}}}}`。
键取自该账号的 `quota.windows[].key`。OpenAI 只配置 `accountWide: true` 的通用窗口。Antigravity 只配置 `modelIds` 非空的分组窗口，预热模型必须属于该组。
`limitPercent` 为 1～100 的整数，省略或 `null` 表示不设上限；`warmup` 省略或为 `null` 表示关闭预热，开启时 `model` 必须是非空且不超过 128 字节的模型 ID。
映射替换该账号全部桶设置；省略 `quotaSettings` 保留原配置，空对象关闭全部上限和桶预热。账号视图以 `quotaSettings` 返回配置

桶预热默认关闭，独立于[定时预热](#账号预热)开关。两种预热共用本平台的预热内容。

**重置与复查**

两平台按上游提供的重置时间登记窗口。重置满 5 分钟后复查额度，本轮仍空闲、账号与模型可用时才预热。复查失败时不发送，至少等 5 分钟再查。未取得重置时间时不推测边界。空闲窗口的倒计时随查询滚动时，保留已登记的较早边界

本周期已观察到用量或触顶，随后在原边界前看到额度恢复至 0% 已用且未触顶时，从该次观测起等 5 分钟再复查。一直空闲的桶仍按原重置时间处理

为发现提前重置，后台只对已开启重置预热、周期超过 5 小时且本周期有过用量或触顶的桶安排额外复查。连续 1 小时未取得新的额度观测时才查询。同一账号的多个桶共用一次查询，失败或重启后仍保留 1 小时间隔。大量账号同时满足条件时分批查询。只开 5 小时桶不会增加这类查询。耗尽或暂停的账号、已到期的非零用量窗口由常规额度任务复查

**Antigravity 分组窗口**

- 同组可分别配置 5 小时和周额度。例如设置 `"gemini-5h":{"limitPercent":90}` 后，已用达到 90% 时，该账号的 Gemini 组停止接收新请求，其他组照常调度。自动使用积分不能绕过上限。重置时间已过或新观测低于上限时解除限制。
- 按模型组核对额度与成功生成记录。组内有本轮使用证据、已触顶、处于冷却或无法确认模型归属时跳过。「零主动探测」模式下不自动查询上游，重置到期后按已有额度和使用记录判断，可手动刷新额度。
- 同组多个窗口同时到期只发一次，优先使用到期桶的模型。已领取的同一轮定时和重置预热互相去重。预热使用账号套餐额度，禁止使用付费积分。

**OpenAI 通用窗口**

本轮存在对应通用桶的请求使用证据或新窗口非零用量时跳过，不把重置前的使用或具名桶用量算入本轮。正常请求的额度反馈即使用量取整为 0% 也保留使用证据，主动额度刷新不会清除；成功的账号预热同样计入。账号限流冷却期间跳过额外查询。

手动或自动用卡确认成功后，已开启预热的通用周桶从确认时间起满 5 分钟复查。额度恢复且本轮空闲时才发送，重试最近一次用卡时沿用原预热进度。
同批到期的通用窗口合并一次请求，领取进度跨重启保留；已领取请求发生超时或取消时不自动重放。
账号停用、凭据不可用、额度耗尽或达到调度上限时不执行预热

任一已设限通用窗口的实际使用率达到或超过上限，该账号暂停接收新请求，在途请求继续。账号状态为 `quota_paused`，可按此状态筛选；停用、凭据错误、上游额度耗尽和限流优先显示。
`quota.pausedWindows` 列出触发窗口的键。`quota.windows` 中每个窗口返回 RFC3339 重置时间 `resetAt` 和按部署时区格式化的 `resetAtDisplay`，重置时间未知时分别为 `null` 和 `—`。
重置时间到达或暂时缺少用量均不证明恢复；所有触发窗口的观测都低于上限或相应配置解除后恢复调度。
专属额度桶不参与判断，此策略不改变账号启用状态和上游额度状态

#### 额度点数

`quota.credits` 缺失为 `null`，含 `hasCredits`、`unlimited` 和 `balance`。余额用原精度十进制字符串，未知为 `null`，零为 `"0"`，独立于重置卡库存

`capabilities.quotaCredits=true` 时，用 `POST /api/admin/accounts/batch-update` 提交 `{ "accountIds": ["acct_..."], "autoUseQuotaCredits": true }`。默认关闭，套餐耗尽即停调。对已耗尽账号开启会复查额度，关闭立即撤销点数放行

| 开启后的场景 | 调度规则 |
| --- | --- |
| 已确认可用 | `hasCredits=true` 或 `unlimited=true` 且无支出限制时可继续请求。余额数值不能单独证明可用 |
| Codex OAuth 通用窗口触顶、点数未知 | 每次耗尽允许下一笔符合条件的原生推理试用一次，**可能扣点**。不另发测试请求。准入冲突归还机会，准入后取消或重启不补发 |
| Codex 明确无点数、受支出或工作区限制、已有额度拒绝或触及管理员用量上限 | 不探测。恢复正常调度须上游确认套餐或点数可用 |
| Antigravity OAuth | 生成时 Cloud Code 的 `enabledCreditTypes` 或 AICode 的 `aicode.enabledCredits` 带 `GOOGLE_ONE_AI`。套餐耗尽后核对 Google 余额与最低门槛。计数不用点数 |

点数不解除凭据错误、停用或冷却，不重发已拒请求

#### 名称、备注与套餐

账号名称是本地显示信息，与账号 ID、上游邮箱和凭据独立。编辑接口的可选 `name` 省略或为 `null` 时保留原值；
提供字符串时去除首尾空白，空字符串清除名称并回退显示邮箱，原始输入最多 512 个 UTF-8 字节且不能包含控制字符。
改名保留账号配置和用量记录，凭据刷新与重新授权保留名称；列表搜索匹配当前名称和邮箱

账号列表和详情返回 `notes`（无备注时为 `null`）。编辑时省略或 `null` 保留原备注；字符串最多 500 个 Unicode
字符，允许换行和制表符，保存时去除首尾空白，空字符串清空备注。备注独立于上游身份，导入时未显式提供备注、
重新授权、凭据刷新及批量调度更新均保留已有备注

账号视图和 Dashboard 账号概览中的 `planType` 保留原始套餐值；`planTypeDisplay` 使用 Provider 提供的最终名称，
前端直接展示。OpenAI 的 `prolite`、`pro`、`promax` 分别显示为 `ProLite`、`Pro`、`ProMax`；
其余已知 OpenAI 套餐使用 Codex `/status` 的名称，例如 `self_serve_business_prolite` 显示为 `Business Premium`，
`self_serve_business_usage_based` 显示为 `Business`。未知 OpenAI 套餐保留原值。
展示名称保留空格和括号，未提供专属名称规则的 Provider 使用通用大驼峰格式。
OpenAI 主动额度刷新和正常响应携带的明确套餐会同步到账号，支持升级与降级；
空值或 `unknown` 不覆盖已有套餐，同族泛化值（如 `team`）保留已知的具体套餐子类型。
账号套餐为空或 `unknown` 时，后端优先用已保存的上游额度响应
中的明确套餐值补全 `planType`。账号页缺少可展示的名称时显示“未知套餐”

#### 账号代理绑定

`outboundProxyId` 绑定已保存的代理，无需出口测试成功。
编辑时省略或 `null` 表示保持原配置，空字符串表示清除绑定并使用部署默认出口。列表和详情返回绑定的
`outboundProxyId`（未绑定时为 `null`，禁用代理仍保留 ID）和不含认证信息的 `outboundProxyEndpoint`
（未配置时为 `null`）。只有显式敏感导出包含完整 URL

`outboundProxySummary` 为绑定代理的摘要，未绑定受管代理时为 `null`。摘要包含名称 `name`、启用状态
`enabled`、最近一次测试的 `lastTestSuccess`（未测试时为 `null`）、`exitIpv4`、`exitIpv6`、
位置解析状态 `locationStatus` 以及保存的 `detectedLocation`，位置字段见[代理位置](#代理位置)。
仅当测试成功、解析状态不是 `failed` 或 `conflict`，且两种出口 IP 均与检测记录一致时，才可将检测位置作为该次测试的出口位置。
禁用代理保留摘要。`outboundProxySummary.requestsBlocked` 只在禁用策略暂停账号活动时为 `true`。此时账号的 `status` 为 `disabled`，账号上的 `enabled` 仍表示手动开关。插件的 `host.auth` 运行时账号和 `host.data.accounts.list` 则返回生效后的启停状态

指定代理后，推理、OAuth 服务端交换/刷新及账号辅助请求使用同一出口；代理失败不会退回直连。
浏览器打开的第三方 OAuth 授权页仍使用浏览器自身网络。
账号出口与连接隔离见 [架构说明](architecture.md#账号出站代理)

### 上游互联快照

内置平台中，启用的 OpenAI API Key 账号支持探测上游互联节点。网关使用该账号的 API 前缀、Bearer 密钥和出站代理
访问 `{base_url}/cpr/link`；地址可指向 CPR 或实现相同协议的其他项目。
保存账号后异步发起首次查询。后台会补查缺少识别记录的账号。明确不支持该协议时保存识别结果并停止周期探测，重启沿用结果，不影响模型请求。
地址、密钥或出站代理变化后重新识别，普通名称、备注编辑保留结果

已有互联快照且额度未耗尽时，后台仅在本地快照满 5 分钟、且有生成请求在该次观测后成功完成时补查。
额度耗尽的账号独立复查，有重置时间时等到重置，没有时等耗尽观测满 5 分钟。闲置账号仍可手动刷新

账号列表返回已保存观测的 Key 预算窗口与池汇总；详情和额度 GET 另含池内逐账号窗口。
查询这些接口不会访问上游，展开节点视图时通过账号详情读取窗口。
`account.upstream` 在账号停用或认证方式不支持互联适配时为 `null`；可探测的账号包含：

| 字段 | 含义 |
| --- | --- |
| `discovered` | 收到有效互联快照后为 `true`，明确关闭共享或不支持协议后为 `false`。其他失败保留当前识别结果 |
| `observedAt`、`observedAtDisplay`、`observedAtRelative` | 上游观测时间及服务端格式化结果，不代表本次页面查询时间 |
| `stale` | 快照是否已过期；过期值仅供查看 |
| `connectionRevision` | 当前连接身份的不可解释标识，用于隔离地址、密钥或出口变化前的展示结果 |
| `lastError` | 当前实例最近同步失败分类：`unauthorized`、`sharing_disabled`、`unsupported`、`rate_limited`、`invalid_response`、`unavailable`；已保存的不支持、共享关闭或互联失权记录重启后仍返回对应分类，同步成功时为 `null` |
| `maxConcurrency`、`requestsPerMinute` | 上游密钥的并发上限和 RPM，零表示不限，未观测到的项为 `null` |
| `pool` | 上游授权公开的账号数量、状态数量及套餐数量，未公开时为 `null` |

互联额度复用 `quota.windows`。上游 Key 账本按实际提供的周期展示，不补造缺失窗口；不限额也保留已用金额。
窗口返回 `amount: { usedDisplay, remainingDisplay, totalDisplay }`，字符串包含单位，美元使用 `$` 前缀；
不限额的总额与剩余额显示为 `∞`，`usedPercent` 为 `null`，金额不换算成 Token。
Key 消费窗口的 `localUsage` 按各自 `[resetAt - windowSeconds, resetAt)` 边界聚合本机请求，
与上游金额和百分比分开展示；未开启或边界缺失时不查询。
上游池内的原生窗口通过 `sourceAccountId` 保留授权 Key 内稳定的匿名账号归属，
不相加为统一余额，`localUsage` 保持缺失；Key 消费窗口与本机账号窗口不返回该字段。
互联窗口返回独立的 `observedAtDisplay` 和 `stale`

手动刷新复用 `POST /api/admin/accounts/quota/refresh`，请求 `{ accountId }`，与原生额度刷新一样等待查询结束并返回账号视图。
手动刷新允许重新探测已确认不支持的连接。不支持协议和明确关闭共享均返回账号视图，`lastError` 分别为 `unsupported` 和 `sharing_disabled`。
其他查询失败通过现有管理错误返回；失败后可回读账号取得更新后的身份与观测。
并发刷新合并，连续手动刷新至少间隔 15 秒，并遵守上游 `Retry-After`，不继承自动重试的长退避。
自动刷新由后台任务执行，刷新节流与临时失败提示属于当前实例的运行期状态，重启后重新建立。

- 收到有效快照时显示 CPR 互联。明确返回不支持协议（HTTP 404、405、501），或返回 `403 peer_sharing_disabled` 时，清除互联身份和共享数据，显示普通 API Key
- 普通 401/403 保留原识别结果并清除已撤销的共享内容。超时、限流、服务异常或无效响应保留原识别结果和已有观测。无观测时 `observedAt` 与 `pool` 为 `null`，额度窗口为空
- 可探测但尚未识别为互联的 API Key 支持手动检测。明确不支持协议的连接停止周期探测，共享关闭的连接按授权退避周期复查

账号停用后停止同步，重新启用后按当前连接的识别结果恢复后台任务

成功同步后，明确的预算访问结论决定账号是否进入 `quota_exhausted`；
有效的 `usage.data.allowed: true` 自动解除更早的耗尽，恢复参与调度。
Key 预算及其访问状态随互联默认公开，不要求开启 `shareQuota`。
快照和预算观测必须仍有效且晚于耗尽事实，重置时间到期、金额变化、缺失状态或查询失败均不代表恢复。
恢复只改变额度状态，凭据错误和独立的 `rate_limited` 冷却仍按各自规则处理

### 账号模型限制

账号列表和详情返回 `modelAccess: { mode, models }`，模型 ID 区分大小写并精确匹配：

| `mode` | `models` | 含义 |
| --- | --- | --- |
| `all` | `[]` | 不额外限制模型，默认值 |
| `allowlist` | 非空 ID 数组 | 仅允许指定模型 |
| `denylist` | 非空 ID 数组 | 排除指定模型 |

最多 256 项，每个 ID 最多 256 字节；重复 ID 去重，不接受空白、控制字符、`__` 前缀或 `*` 通配符。
允许保存当前上游目录尚未返回的 ID。限制按全局模型映射后的上游 ID 判断，不扩大账号本身的上游权限。
刷新模型目录不修改已保存的模型限制。
图像、搜索、插件适配模型和映射目标可能不在目录中，目录缺失本身不代表模型失效。
例如 Plus 设置 `allowlist` 并选中 luna 的实际 ID，Pro 设置 `denylist` 并选中同一 ID，即可严格分流；
Pro 使用 `all` 时也能参与 luna 调度。套餐名称不自动生成或修改规则

原生 OpenAI Responses 按账号当前凭据和套餐最近一次成功同步的目录选号。目录未列出的模型在刷新期间或刷新失败后仍被排除。
普通请求的账号白名单精确包含映射后的上游 ID 时，允许该账号尝试目录外模型。当前凭据和套餐没有目录时，普通请求也可在账号模型政策允许的范围内交由上游验证。显式 Daybreak 请求始终需要[该账号对应模型的档位声明](#模型目录查询与导出)。
账号禁用、Key 分组、认证类型、黑名单和模型冷却仍参与选号。xAI 按账号模型政策与有效的套餐目录筛选

原生 OpenAI Responses 上游返回 `error.code=model_not_found`，且状态为 400／403／404 或流内错误未提供状态时，
该账号与模型组合冷却 30 分钟；其他模型仍可使用该账号。仅消息提及模型不支持不触发冷却；
`unsupported_value` 属于请求参数错误，原样交回客户端，不触发换号或模型冷却。
冷却按凭据版本隔离，不修改 `modelAccess`，也不解除原生续写的固定账号约束。OpenAI 的受管上游适配器不应用原生目录限制和模型拒绝冷却

单账号更新或批量更新省略 `modelAccess` 时保留原值，显式提交 `{ "mode": "all", "models": [] }` 清除限制。
批量接口的调度、分组、模型与代理字段均可省略；省略的字段保持各账号原值。
提供 `groupIds` 时替换完整分组集合，提供 `concurrencyLimit: null` 时恢复继承运行参数。
单账号和批量更新省略 `rpmLimit` 时保留原值，提交 `null` 恢复继承，提交 0～4294967295 的整数设置该账号的 RPM

模型限制覆盖生成与计数（Responses 含 WS 和上下文压缩、Chat Completions、Messages、GenAI）、Images 生图与编辑、独立 Search。重试、亲和及换号同样受限，无合规账号即报错。在途沿用快照，新请求用发布配置

| 入口 | 判断依据 |
| --- | --- |
| Images、Search | 取原始正文模型 ID，不查目录或全局映射，可手填未收录的 ID。缺失、重复或不可识别时，账号须为 `all`，若 Key 已绑定分组，至少一个启用组须包含该账号且允许全部模型。Search 选号不约束插件后续主动改写 |
| Live | 归一后的语音模型 |
| 听写、无模型的 MCP 及媒体文件 | [分组功能权限](#分组功能权限)，无需 `all` |
| [独立 Provider 端点](#独立-provider-端点) | 按目标模型和操作检查授权。无模型但使用账号时，账号与授权组都须为 `all` |
| 管理员连接测试 | 候选取目录和账号白名单。跳过普通模型政策、目录资格与模型拒绝冷却。成功仅证明指定账号可用所测端点和模型 |
| `/v1/models` 及单模型查询 | OpenAI、xAI、Antigravity 至少一个实际发现模型的来源账号须在 Key 范围且政策允许。同平台未发现该模型的 `all` 账号无效。原生目录保留来源选择及完整对象 |

### 独立代理管理 / Managed Proxies

所有端点要求管理员身份。所有响应只返回去掉认证信息的 `endpoint`，不会返回完整 URL

| 方法 | 路径 | 请求 | 结果 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/proxies` | `page`、`pageSize`（1-200）、`search`（名称） | `{ items, page }` |
| `GET` | `/api/admin/proxies/accounts` | `proxyId`、`page`、`pageSize`（1-200）、`search`（账号名称或邮箱） | `{ items, page }` |
| `POST` | `/api/admin/proxies/accounts/remove` | `{ proxyId, accountId }` | `{ configRevision }` |
| `POST` | `/api/admin/proxies/create` | `[{ name, proxyUrl, location?, autoLocation?, maxWebsocketConnections? }]` | 逐项结果 `{ items }`，成功项的 `data` 为 `{ record, configRevision }` |
| `POST` | `/api/admin/proxies/update` | `{ id, revision, name, enabled?, disabledPolicy?, proxyUrl?, location?, autoLocation?, maxWebsocketConnections? }` | `{ record, configRevision }` |
| `POST` | `/api/admin/proxies/probe` | `{ proxyUrl, useDeploymentProxy?, detectLocation? }` | 测试未保存的地址、部署默认出口或服务器直连出口，返回连通性及可选位置结果，不创建代理 |
| `POST` | `/api/admin/proxies/test` | `[{ id, revision, detectLocation? }]` | 逐项结果 `{ items }`，成功项的 `data` 为最新代理记录 |
| `GET` / `POST` | `/api/admin/proxies/targets` | GET 读取；POST 用 `{ revision, targets: [{ name, url }] }` 替换 | 返回当前目标列表及其版本，版本冲突返回 409 |
| `POST` | `/api/admin/proxies/targets/test` | `{ proxyIds, targetName, revision }`，1–100 个不同代理，使用目标列表的版本 | 按输入顺序返回逐项结果，成功项为 `{ proxyName, result }`。目标版本冲突或容量不足时停止派发，保留已开始的结果 |
| `POST` | `/api/admin/proxies/delete` | `[{ id, revision }]` | 逐项结果 `{ items }`，成功项的 `data` 为 `{ configRevision }` |

`probe` 的 `proxyUrl` 必填，空字符串默认测试服务器直连，同时传 `useDeploymentProxy: true` 则测试部署默认出口。指定代理地址时不能同时传 `useDeploymentProxy: true`；非空值须为合法代理 URL，`null`、省略或非法地址均拒绝。
探测不创建代理或修改账号绑定

#### 批量添加、测试与删除

账号、分组、密钥和代理删除都使用对应的 `/delete` 接口。单条操作传一个元素的数组，批量操作一次提交完整数组。空数组、超出接口上限或 ID 重复时整批返回 4xx，不执行任何删除。
代理添加、常规测试与删除统一接收 1–100 项数组。响应为 `{ items: [...] }`，按输入顺序返回等长数组。
每项为 `{ status: "succeeded", data }`、`{ status: "failed", problem }`
或 `{ status: "skipped" }`。请求的 JSON 格式、数组形状或数量不合法，或同批测试、删除包含重复的代理 ID 时，返回 4xx，不执行任何项。
请求成功时返回 HTTP 200，调用方按每项的状态展示结果。请求中断后先刷新核对，禁止自动重试整批。

- 分组删除、密钥删除、代理删除和代理添加各自在一次数据库事务中提交。成功项共享一个配置版本并分别记录审计。没有成功项时不推进配置版本，事务或审计写入失败时整批回滚。
- 分组或代理被引用、代理版本不符等冲突只影响当前项。密钥删除在首个失败处停止，后续项为 `skipped`。账号删除按平台分别提交，前面已提交的平台不受后续失败影响。
- 代理字段、名称或位置校验失败只影响当前项。已存在的 URL 返回冲突，同批重复的新 URL 只添加第一条有效记录。
- 网络探测在事务外执行，每批最多并发两条，与单条探测共用四条并发上限。遇到服务异常时停止派发新探测，已开始的探测等待结果，其余标记为 `skipped`。停止等待不会撤销已提交的操作。

代理添加默认只返回保存结果。使用查询参数 `testAfterCreate=true` 时，服务端在保存后对成功项执行出口测试，已自动定位的代理复用该次探测。
成功项的 `data.test` 使用相同的逐项结果格式，测试成功时其中的 `data` 为更新后的代理记录。测试失败或跳过不改变保存结果，无须重复添加

`record` 包含 `id`、`name`、`enabled`、`disabledPolicy`、`endpoint`、`hasAuthentication`、`revision`、`accountCount`、`location`、
`autoLocation`、`detectedLocation`、`maxWebsocketConnections`、`lastTestAt`、
`lastTest: { success, latencyMs, exitIp, exitIpv4, exitIpv6, message, location }`、`createdAt`、`updatedAt`。
未测试时 `lastTestAt` / `lastTest` 为 `null`。连通性失败返回 HTTP 200 和 `lastTest.success=false`；
记录版本过期、重复 URL 或代理正在用于账号导入时对应 409，并发测试满载对应 429；
添加、测试和删除在各项的 `problem.status` 返回这些状态，其他单项接口使用 HTTP 状态码

#### 关联账号与解绑

代理列表的 `accountCount` 和关联账号明细只统计内置账号。明细按需查询，每项包含 `id`、`name`、`email`、`provider`、`enabled`、
`authenticationKind`、`planType`、`planTypeDisplay`、`upstream` 和 `groups: [{ id, name, color, enabled }]`，
不返回账号凭据。默认每页 20 条，按名称、ID 稳定排序；搜索不区分大小写，匹配名称或邮箱的字面子串。
不存在的代理返回 404，未绑定账号或没有匹配结果时返回空页。数量与当前页对应同一查询快照

`upstream` 复用账号列表的互联观测结构和发现状态语义，只读取本地观测，不触发远端刷新

移除关联账号只清除指定账号的代理绑定与连接地址，使其使用部署默认出口，保留凭据、调度参数与分组。
若账号已不再绑定请求中的代理，则返回 409

删除时传入各代理的 `revision`。每个代理的删除与账号解绑在同一事务内完成。删除成功后，关联的内置账号清除代理绑定与连接地址，保留其余设置，新请求使用部署默认出口。
版本冲突、账号导入占用或插件来源、插件包、插件账号仍在引用时，该项返回 `problem.status: 409`，代理与账号绑定保持不变，其余项继续执行。即使 `accountCount` 为零也要先[解除依赖](plugins.md#独立-provider)。提示区分当前阻断原因，不列出插件账号

#### 连接上限与启停

`maxWebsocketConnections` 为此代理的 OpenAI Responses 上游 WS 连接上限，范围 0–4294967295，0 表示不限制。
创建时省略默认为 0，更新时省略或 `null` 保留原值。关联账号共享预算，修改后新请求使用新值，已存在的连接仍计数。
容量回收、等待及多实例边界见[部署说明](../deploy/README.md#公网访问)

更新省略 `proxyUrl` 保留认证；连接配置改变时清除测试结果并更新所有绑定账号。
测试结果只在请求中的版本仍匹配时保存

代理默认启用。更新 `enabled: false` 后保留配置、测试结果和账号绑定。省略 `enabled` 保留当前状态，省略 `disabledPolicy` 或传 `null` 保留原策略。策略只在代理禁用时生效。

| `disabledPolicy` | 关联的内置账号 |
| --- | --- |
| `deployment_default` | 新建和已有代理的初始值。使用部署默认出口，停用代理的位置覆盖 |
| `pause_accounts` | 停止调度和所有上游请求，包括凭据刷新、额度查询、模型拉取、账号连接测试和重新授权 |

暂停期间仍可查看本地数据、编辑本地设置或解绑代理。直接发起受限的账号操作时，管理接口返回 HTTP 409。启用自动迁移的会话可按调度规则更换账号。
重新启用代理后恢复原出口及位置规则。解绑成功只解除该账号的代理暂停，删除代理成功则解除所有关联内置账号的代理暂停，解绑后的账号使用部署默认出口。操作失败时原绑定与暂停状态保持不变。解除代理暂停不会改变账号的手动开关，也不会解除其他调度限制。独立平台始终跳过绑定禁用代理的账号。
禁用代理仍可执行连接测试，但不能以 ID 选择用于账号绑定、新的账号授权、导入或插件下载

#### 代理位置

`detectLocation: true` 在测试连接时解析出口位置；结果 `location.status` 为 `notRequested`、
`detected`、`failed` 或 `conflict`。`detected` 携带 `location`，`failed` 携带安全错误说明；
位置查询失败不等同于代理连接失败；检测结果不会自动开启持续跟随。
API 的 `autoLocation` 默认为 `false`；开启时使用已检测位置，测试连接会刷新检测结果。
`detectedLocation` 保存 `{ location, exitIpv4, exitIpv6, detectedAt }`，手动位置独立保留

`location` 为 `null` 或完整对象 `{ country, region, city, timezone }`。国家代码为两位大写 ASCII 字母；
地区、城市禁止控制字符，去除首尾空白后须为 1–128 个字符；时区必须是有效 IANA 名称，例如 `Asia/Tokyo`。
创建时省略或 `null` 表示继承全局；更新时省略表示保留，`null` 清除覆盖，完整对象替换覆盖。
只改位置不清空连通性测试结果，也不更改账号凭据版本

关联账号的 OpenAI/Codex Responses 请求（HTTP/SSE、WebSocket）优先使用代理位置，否则使用全局
运行设置中已开启的 `requestLocation`。Codex OAuth 请求的顶层国家字段由[请求国家策略](#请求位置)控制。
位置覆盖同时更新客户端时间上下文的时区和 Web Search 的结构化位置，未启用覆盖时这两项保留客户端原值。
全局覆盖按请求冻结，保存后对新请求生效。代理覆盖按每次执行选定的账号解析，包括换号和换出口。
位置覆盖不改变 epoch 时间戳、真实出口 IP、服务或管理端时区、数据驻留约束及 xAI 请求

时间上下文支持以下两种消息，文本块均为 `type: "input_text"`：

| 消息角色 | 完整 XML 根标签 | 内容分类 |
| --- | --- | --- |
| `user` | `environment_context` | `environments.environment_context` |
| `developer` | `codex_apps_client_time_context` | `additional_content.codex_apps_client_time_context` |

文本去除首尾空白后须由对应标签完整包围且为合法 XML，只替换根节点直属的 `timezone`。
`current_date` 保留客户端原值，不按请求时间刷新历史日期，也不根据仅有的日期推算目标时区日期。
有 `internal_chat_message_metadata_passthrough.content_item_kinds` 数组时，文本块的对应分类须匹配上表；
没有分类时，按消息角色和完整 XML 识别。
显式标为 `user.text` 或其他分类的内容、普通聊天中引用的示例、工具结果及无法解析的上下文保持原样。
客户端实际本机时区不受影响，工具读取本机时区后的输出仍可包含真实值；排查见
[时区与客户端环境信息](../deploy/README.md#时区与客户端环境信息)

#### 站点与出口测试

站点测试目标在部署内共享，最多 32 项。名称去除首尾空白后唯一，长度为 1–100 个字符；地址为最多 2048 字节的 HTTPS URL，不含用户凭据或片段。测试只接受已保存的代理和目标名称，目标配置变化后重新读取列表。管理端一次提交所选代理和同一个目标。服务端每批最多并发两条探测，与出口探测共用并发额度

站点测试发起 GET 并保留首个 HTTP 状态。收到响应时 `result` 包含 `kind: "http"`、`status`、`latencyMs` 和可空的 `exitIp`；只有成功的 `/cdn-cgi/trace` 响应才尝试读取 `ip=`。连接失败时返回 `kind: "failed"`、`latencyMs` 和 `message`。结果只在当次请求返回，代理的 `lastTest` 和检测位置仍由出口探测维护

出口探测按所选路径并发访问 `https://ipv4.icanhazip.com/` 和 `https://ipv6.icanhazip.com/`，
分别验证并记录 IPv4 和 IPv6 出口地址。任一地址族可用即判定连接成功。超时 15 秒，每进程最多同时测试 4 条。
如果代理按目标域名分流，访问模型服务时的出口可能与探测结果不同。
解析位置时还会向 `https://ipwho.is/<出口 IP>` 查询地理位置，出口 IP 会发送给该第三方服务；
自定义位置和时区不改变这些探测请求
探测器复用 OpenAI 的证书信任配置：优先读取非空的 `CODEX_CA_CERTIFICATE`，
其次读取 `SSL_CERT_FILE`，并保留系统根证书；证书配置错误不会回退为不验证证书。
出口测试结果仅供诊断，不限制代理的选择和绑定；未测试或测试失败的代理仍可使用。
出口测试通过不表示 Provider 账号权限或额度可用；账号可用性使用账号连接测试。

#### 导入与授权期间的代理

导入请求可以携带顶层 `outboundProxyId`，在令牌交换前解析为默认出口；文件中显式的代理配置优先。
文件及 AT/RT 导入从凭据交换到落库期间保护所选代理；此时修改、删除或写入测试结果返回 409，
避免已轮换的凭据因代理状态变化而丢失。完成导入或请求取消后自动释放保护。
OAuth 等待回调期间允许修改代理。提交时若代理已删除、停用，或地址、WebSocket 连接上限与授权开始时不匹配，须使用有效代理重新发起授权

### 账号连接测试 SSE

`GET /api/admin/accounts/connection-test` 固定探测请求指定的账号，采用当前全局客户端身份，不参与普通账号轮换。成功流沿用
`test_start`、`request`、`content`、`test_complete` 事件；失败事件为：

```json
{
  "type": "error",
  "source": "upstream",
  "gatewayErrorCode": "rate_limited",
  "sendState": "sent",
  "proxyHint": null,
  "error": "upstream unavailable",
  "providerErrorCode": "usage_exhausted",
  "providerErrorType": "invalid_request_error",
  "upstreamStatus": 429,
  "upstreamContentType": "application/json",
  "upstreamBody": "{\"error\":{...}}"
}
```

所有连接测试事件都包含服务端发出时的 `occurredAt`、完整 `occurredAtDisplay` 和短 `timeDisplay`。
浏览器本地取消或断网没有服务端发生时间，应保持事件顺序和状态，不伪造时间戳

- `source` 为 `gateway`、`provider` 或 `upstream`：分别表示尚未进入 Provider、Provider 本地且未发送、
  已发送/可能已发送或已经捕获到上游事实
- `gatewayErrorCode` 是 `GatewayErrorKind` 的稳定机器值，管理端据此生成中文摘要
- `proxyHint` 仅在 Provider 发送前失败且有代理诊断时返回：`invalid_configuration` 表示代理配置无效，
  `unreachable` 表示无法连接代理端点，`tunnel_failed` 表示代理隧道协商失败。
  `check_proxy` 表示本次使用代理且建连失败，不能据此判定故障在代理；无提示时为 `null`
- `sendState` 为 `not_sent`、`sent`、`ambiguous`，非 Provider 错误为 `null`
- `upstreamStatus` 可单独返回；`upstreamContentType` 和 `upstreamBody` 仅在有可展示的原始响应时返回
- Antigravity 的 `providerErrorCode` 取 Google ErrorInfo 的 `reason`，`providerErrorType` 取 Google 的 `status`。
  `error` 优先展示可安全返回的上游消息，缺失时使用网关提示。验证链接不随连接测试返回

### 后台导入任务

管理端通过后台任务导入账号，关闭页面不会取消执行。`submissionId` 为客户端生成的 UUID；同一管理员在任务记录
保留期间使用相同标识和相同输入重新提交，会返回已有任务，内容改变则返回 409。修改输入须使用新标识

每个任务接受 1–200 个 `items`，请求体上限为 4 MiB。每个条目遵循下节的 Provider 文档与设置合同，独立处理
并返回结果。批量 AT / RT 按非空输入顺序拆成单账号条目，因此可逐条统计；
管理端上传的 OpenAI JSON 文件按 `accounts` 数组拆成单账号条目，每项保留该账号引用的代理，
成功与失败分别记录；xAI、插件文档及直接调用导入 API 的多账号文档仍由 Provider 按自身语义处理。
管理端一次提交一个任务。条目数或请求体大小超限时整单拒绝，不创建任务。同一输入手动重试时复用提交标识，已创建任务不会重复执行。
一个未拆分的文档可导入多个账号，条目成功数与入库账号数可能不同

摘要字段为 `taskId`、`createdAt`、`finishedAt`（未结束为 null）、`stopRequested`、`total`、`counts`。
`counts` 包含 `pending`、`running`、`succeeded`、`failed`、`unknown`、`skipped` 和 `importedAccounts`。
详情追加 `items: [{ index, provider, status, accountIds, problem }]`，`index` 从 1 开始；`status` 对应上述前六类状态。
失败及结果未知的条目保存结构化 `problem`，可按当前语言重新显示。其余条目该字段为空。列表返回 `{ items: [摘要] }`。结果未知时保留 `unknown`，先核对账号目录再决定是否重新导入；服务端不自动重试凭据交换。
停止请求可重复调用，已结束的任务保持原结果；未知、已过期或其他管理员的任务 ID 返回 404

所有后台导入共享 3 个执行槽位；
最多接受 8 个未结束任务、保留 100 个任务，达到上限返回 429。成功、失败或跳过后立即释放对应输入，
终态结果保留 1 小时后自动清理。同一管理员可向任一 Gateway 查询、停止或按原标识重复提交任务。
只有接收请求的进程持有输入。进程丢失后，执行租约过期时未开始的条目标记为 `skipped`，无法确认结果的条目标记为 `unknown`。已提交的账号不受影响

### 账号能力、导入与 OAuth

敏感账号导出要求所选每个账号均具有 `credentialExport` 能力。任一账号不支持时，服务端在读取凭据前拒绝整批请求

账号列表及额度详情中的 `capabilities` 由服务端按账号生成，客户端按各布尔字段独立展示操作

- `quota`、`quotaRefresh`、`quotaForecast` 分别控制额度读取、刷新和[预测](#周月额度预测)。接入 CPR 互联服务时，支持互联认证的已启用账号可通过刷新探测上游，无需预先取得上游快照
- `profile`、`subscription`、`avatar`、`resetCredits` 和 `consumeResetCredit` 分别控制资料、订阅、头像、重置卡查询及消费
- `credentialRefresh`、`reauthorize`、`credentialExport` 和 `modelCatalogDownload` 分别控制刷新凭据、重新授权、导出凭据和下载模型目录

能力是查询时的投影，不能代替实际操作的权限校验，也不保证上游可用

#### 账号导入格式

导入的 `data` 必须是 JSON object，Admin API 请求上限为 64 MiB；Provider 可以收紧限制，
当前 xAI 导入上限为 16 MiB。内部 schema 由目标 Provider 独占解释：

- OpenAI 接受单账号 OAuth 或 API Key 文档、`accounts` 数组（最多 200 项）、[CPR 账号文件](#cpr-账号文件) 和含代理引用的 sub2api 导出
- OpenAI OAuth token 字段接受 `accessToken`、`refreshToken`、`idToken`，以及官方
  `auth.json` 中的 `access_token`、`refresh_token`、`id_token`，可以嵌套在 `tokens` 等账号 object 内；
  每项至少包含 AT 或 RT。仅含 `OPENAI_API_KEY` 的客户端代理配置不是 OAuth 账号导入材料；
  RT-only 会在导入时换取 AT，已知过期的 AT-only 会拒绝导入，其他 AT-only 不具备自动续期能力
- 内置平台的 CPR 账号条目接受 `outboundProxyUrl`；OpenAI 还会解析 sub2api 的 `proxy_key` 和顶层 `proxies`。
  代理在 token 刷新前绑定。缺失、重复、停用、带到期时间或配置回退策略的 sub2api 代理会拒绝导入
- xAI 从单账号 object 或 `accounts` 数组中提取 OAuth token；并发、优先级等字段不参与认证
- xAI 批量导入逐条独立校验：失败条目跳过并记录日志，不中断其余条目，仅当没有任何条目成功时整个导入才报错
- xAI 接受 `authentication_kind: "api_key"` 的独立凭据，使用 Responses 上游；可与 OAuth 账号并存
- Antigravity 接受单个 API Key 文档或[CPR 账号文件](#cpr-账号文件)，文件可包含 OAuth 与 API Key 账号；OAuth 使用内置注册验证 refresh token 与 Google 身份，文件中的身份、套餐及权限只作历史记录
- OAuth 导入由目标 Provider 完成必要的 token exchange 或身份投影。API Key 导入校验凭据格式与地址，不调用 OAuth 或 ChatGPT 身份接口；可用性由模型目录和连接测试验证

#### API Key 账号

API Key 账号使用以下独立凭据形态：

```json
{
  "provider": "openai",
  "data": {
    "authentication_kind": "api_key",
    "name": "团队上游",
    "base_url": "https://api.example.com/v1",
    "api_key": "<upstream-api-key>",
    "protocol": "responses",
    "transport": "http"
  }
}
```

上述 `protocol` 与 `transport` 仅适用于 OpenAI。`protocol` 可省略（默认 `responses`）或设为 `messages`，两者都使用 `provider: "openai"`。
`base_url` 是 API 前缀，不会自动补 `/v1`，支持根路径和自定义前缀。
Responses 上游追加 `responses`、`models`、`images/generations`、`images/edits` 或 `alpha/search`；
Messages 上游追加 `messages`、`messages/count_tokens` 或 `models`。官方 Anthropic 的前缀为 `https://api.anthropic.com/v1`

地址允许 HTTP(S)、内网 IP 与容器名，禁止 URL 认证信息、查询串和 fragment。**HTTP 明传 API Key 与正文，仅限可信网络**

| OpenAI 协议 | `transport` | 认证 |
| --- | --- | --- |
| Responses | 默认 `http`，可选 `prefer_websocket` | Bearer |
| Messages | 仅 `http` | `x-api-key`、`anthropic-version` |

两者均不带 OAuth Cookie 或 ChatGPT 身份。目录取 API 前缀下的 `/models`，按账号及凭据版本隔离

- Responses 用服务端 Codex 画像 `client_version` 查询，以保留级联 CPR 思考档位，也接受普通 `data` 列表。仅当 400 / 422 以 `unknown_parameter` 或 `unsupported_parameter` 明确拒绝该参数时，去掉参数重试一次
- OpenAI API Key 目录用于发现。显式 Daybreak 选档须原生目录声明，其他请求见[账号模型限制](#账号模型限制)
- 每次导入新建账号。修改用 `/api/admin/accounts/update` 的 `connection`。导出保留协议、传输及明文密钥，须确认敏感导出

xAI 和 Antigravity 的 API Key 文档使用相同的 `authentication_kind`、`base_url`、`api_key` 字段，可选名称字段为 `name`。
省略 `protocol` 和 `transport`，协议由 Provider 确定：

| Provider | 上游协议 | API 前缀示例 | 追加的路径 |
| --- | --- | --- | --- |
| `xai` | Responses | `https://api.x.ai/v1` 或中转的 `/v1` | `models`、`responses` |
| `antigravity` | GenAI | `https://relay.example/antigravity/v1beta` | `models`、`models/{model}:{action}` |

两者使用 HTTP/SSE，不增加 Responses、Messages、GenAI 之间的转换。xAI 使用 Bearer 认证，Antigravity 使用 `x-goog-api-key`。
GenAI 的 `action` 支持 `generateContent`、`streamGenerateContent` 和 `countTokens`。
Antigravity 目录保留原生模型字段并读取分页；声明了 `supportedGenerationMethods` 时，按其生成与计数能力选路。
API Key 不执行 OAuth 续期、官方身份或订阅额度查询，401 会使密钥账号失效，修改连接后可重新测试。
模型目录、固定账号连接测试、导出与本地累计用量沿用现有管理入口

sub2api 的 `platform=openai`、`type=apikey` 使用 `credentials.base_url` / `credentials.api_key`；
导入时按其端点规则将服务根、版本前缀或完整 `/responses` 地址转换为 API 前缀，缺省地址为官方 `/v1`。
非空模型映射、请求头覆盖、其他协议和启用的 `extra.openai_*` 设置尚未适配，返回输入错误，需先移除并在本项目重新配置

OpenAI Responses API Key 账号与 OAuth 共用 Responses、Images 和 standalone Search 请求与响应链路，
包括 Responses Lite 和原生压缩协议的透传，实际支持情况由上游决定；不提供独立 compact 路由。
Messages API Key 账号支持原生生成与输入计数，通过直接转换承接 Chat 入站；不提供 Images、standalone Search、听写、Live 或 Responses 原生续接能力。
模型目录、连接测试和本地用量统计可用；OAuth 刷新/重新授权、ChatGPT 额度、个人资料、订阅和重置卡不适用。
客户端的 `image_generation` 和 `X-OpenAI-Actor-Authorization` 声明不改变账号的实际能力。

#### 批量导入 AT 与 RT

批量导入 AT / RT 使用 `accounts` JSON 数组，最多 200 项，不接受纯文本 token 列表。例如：

```json
{
  "provider": "openai",
  "data": {
    "accounts": [
      { "accessToken": "eyJ..." },
      { "accessToken": "eyJ...", "refreshToken": "rt_...", "idToken": "eyJ..." }
    ]
  }
}
```

RT-only 使用同一形状，只提交 `refreshToken`。不得把真实 token 写入日志、issue、fixture 或文档

#### 导入设置与导出字段

账号导入与首次 OAuth complete 可附带 `settings: { enabled, concurrencyLimit, weight, groupIds, rpmLimit?, name?, notes?, modelAccess?, platformIcon? }`。
提供 `settings` 时前四项均必填，`concurrencyLimit: null` 继承运行参数，否则为 1–4294967295 的整数；
`weight` 为 1–100，`groupIds` 为完整分组集合。设置应用于本次导入的全部账号，包括匹配到的已有账号，
与凭据在同一事务内提交；分组不存在时整次回滚。省略 `settings` 时新账号使用默认设置并保持未分组，
已有账号的分组、权重、并发与 RPM 设置保持不变。
`rpmLimit` 与单账号更新的取值相同。省略时新账号继承默认值，已有账号保留原值。可选 `notes` 与编辑备注使用相同的校验和清空语义，省略或 `null` 保留已有备注；
管理端新建表单留空时省略 `notes`。重新授权不接受 `settings`，凭据刷新保留账号设置

可选 `name` 与编辑名称使用相同的长度和控制字符约束，仅在单份导入数据解析出一个账号时覆盖名称。
省略、`null`、留空或多账号导入均保留导入数据或服务商提供的名称；管理端批量导入不提交 `name`。
API Key 账号未指定名称时默认使用「密钥账号」

账号可在导入、首次 OAuth complete 的 `settings.platformIcon` 或编辑的 `platformIcon` 选择管理端内置的单色品牌图标（例如 `DeepSeek`）。
选择仅作用于本次操作的账号，与上游地址无关。省略字段或 `null` 保留已有选择，新账号使用默认图标；空字符串恢复 Provider 默认图标。
连接变更、凭据刷新和重新授权保留账号图标。账号列表和详情的 `platformIcon` 返回当前选择，默认时为 `null`

账号列表的每个 item 返回轻量 `groups: [{ id, name, enabled }]`

#### CPR 账号文件

管理端下载的 JSON 按平台分组。导出接口在同一层额外返回 `fileName`，供浏览器命名文件。文件可能包含明文令牌、API Key、Cookie 和代理认证信息，仅导入可信来源的文件

```json
{
  "version": 1,
  "exportedAt": "2026-12-12T18:00:00+00:00",
  "documents": [
    {
      "provider": "xai",
      "accounts": [
        {
          "authenticationKind": "api_key",
          "label": "推理服务",
          "email": null,
          "userId": null,
          "accountId": null,
          "planType": null,
          "credentials": { "schemaVersion": 2, "apiKey": "<api-key>" },
          "connection": { "baseUrl": "https://api.x.ai/v1" },
          "modelAccess": { "mode": "all", "models": [] }
        }
      ]
    }
  ]
}
```

- 账号文件要求 `version: 1` 和非空 `documents`。调用导入接口时按平台拆成 `{ provider, data: { accounts: [...] } }`，每组至少一个账号。扩展平台的自定义文档以 `{ provider, document }` 保存，导入时将 `document` 传给 `data`
- `label` 是本地名称，`userId`、`accountId` 是上游标识。文件不包含本地账号 ID、状态、分组、调度设置或使用记录。有代理时包含 `outboundProxyUrl`，有连接参数时包含 `connection`
- `credentials.schemaVersion` 为 2。OAuth 使用 `accessToken`、`refreshToken`、`accessTokenExpiresAt`、`nextRefreshAt`、`scopes`。权限用字符串数组，时间用 RFC 3339，未知的可选凭据字段用 `null`。导出读取当前快照，不触发刷新

| 平台与认证类型 | 其他凭据字段 | 连接参数 |
| --- | --- | --- |
| OpenAI `oauth`（含 PAT） | `installationId`、`clientId`、`idToken`、`principal`、`cookies` | `transport` |
| xAI `oauth` | `clientId`、`tokenType`、`idToken`、`refreshTokenExpiresAt` | `baseUrl` |
| Antigravity `oauth` | `registration`（注册指纹）、`subject` | 无 |
| OpenAI `api_key` | `apiKey`、`installationId` | `baseUrl`、`protocol`、`transport` |
| xAI、Antigravity `api_key` | `apiKey` | `baseUrl` |

OpenAI OAuth 的 `principal` 包含 `oauthSubject`、`poid`，`cookies` 保留名称、值、域、路径、`hostOnly`、`secure` 和 `expiresAt`。其中只包含登录会话和设备标识，不包含 Redis 缓存的 Cloudflare Cookie。两项仅作快照，导入时重新确认身份，不回放文件中的 Cookie

xAI OAuth 在刷新前跳过名称或邮箱无效的条目。导入时若刷新了访问令牌，网关会重新安排下次刷新。若继续使用原刷新令牌，则保留文件中的 `refreshTokenExpiresAt`

内置平台均导出 `modelAccess`，重新导入时恢复。显式提供的 `settings.modelAccess` 覆盖文件中的政策。
导入条目未提供 `modelAccess` 且 `settings` 未指定该字段时，新账号默认 `all`，已有账号保留原值；凭据刷新、重新授权和目录刷新均保留政策。
sub2api 的 `credentials.model_mapping` 不转换为本项目的账号模型限制

#### 编辑账号连接

编辑 API Key 账号时，在 `POST /api/admin/accounts/update` 的账号设置中附带 `connection`：

```json
{
  "accountId": "acct_...",
  "enabled": true,
  "concurrencyLimit": null,
  "weight": 1,
  "groupIds": [],
  "connection": {
    "baseUrl": "https://api.example.com/v1",
    "protocol": "responses",
    "transport": "http",
    "apiKey": "..."
  }
}
```

省略 `connection` 只更新设置。省略 `connection.apiKey` 保留密钥，空字符串无效。`GET /api/admin/accounts/detail` 不回显密钥或 token，不适用时省略连接字段

| 账号 | 可写连接 | 详情字段 |
| --- | --- | --- |
| OpenAI API Key | `connection.protocol` 可选 `responses` 或 `messages`，缺省保留。`connection.transport` 可选 `http` 或 `prefer_websocket`，Messages 仅限 HTTP。切协议须同传合法组合 | `credentialConfiguration: { base_url, protocol, transport }` |
| xAI、Antigravity API Key | 仅 `{ baseUrl, apiKey? }`，不传 `protocol` 或 `transport` | `{ base_url }` |
| Codex OAuth | 仅 `connection: { transport }`，不传协议、`baseUrl`、`apiKey` 或 OAuth token | `{ transport }` |

账号 ID、Provider、认证类型不可改，不接受通用凭据文档。凭据与设置同事务保存，失败均不落库。更新推进凭据 revision，目录与连接失效，旧会话不得静默续接新上游

#### OAuth 授权与重新授权

OAuth start 使用：

```json
{
  "provider": "openai",
  "name": "account name",
  "accountId": null
}
```

`start` 成功返回 HTTP 201，正文为 `{ flowId, authorizationUrl, expiresAt }`。打开 `authorizationUrl` 完成登录，将同一 `provider`、原样的 `flowId` 和平台要求的回调地址或授权码作为 `callbackUrl` 提交到 `complete`。完成后也返回 HTTP 201，正文为 `{ accountId }`。未完成且已过期时重新发起授权

`name` 必填，可传空字符串使用上游邮箱展示；非空名称按[账号名称规则](#查询与账号字段)校验。重新授权时只在 `start` 中指定目标 `accountId`，无需传凭据版本或旧令牌。仅发起流程的管理员可完成授权。首次授权可提交[导入设置](#账号能力导入与-oauth)，重新授权保留原设置

账号保存后的 24 小时内，同一管理员用同一 `provider` 和 `flowId` 重试 `complete` 会收到已保存的账号结果。重试须通过请求格式校验，新的回调地址和设置不会再次生效

#### Antigravity OAuth

Antigravity 使用官方统一登录的内置 OAuth 注册，授权请求携带 PKCE S256、离线访问和 `https://www.googleapis.com/auth/flexible-api`。取得刷新令牌后，按个人账号的 consumer 权限范围换取业务访问令牌，再通过 Google OAuth2 userinfo 验证身份。续期和导入同样显式申请业务范围，首次授权或导入的令牌响应未返回范围时，通过 tokeninfo 查询获授权限。部署配置无需提供 Google OAuth 参数

OAuth 服务端请求使用 HTTP/1.1。同一轮 token、userinfo 和 tokeninfo 请求使用同一[全局客户端画像](#antigravity-上游客户端身份)

Google 授权后跳转至 `https://antigravity.google/oauth-callback`，将页面显示的授权码粘贴回账号页。`complete.callbackUrl` 接受该授权码，也接受包含 `code` 和匹配 `state` 的完整官方回调地址。授权码通过当前管理员的 `flowId` 和对应 PKCE verifier 交换，不能跨流程使用

凭据绑定 OAuth 注册身份，使用其他 Client ID 取得的刷新令牌不能用于当前注册。已有账号显示需要重新授权时，从账号页重新授权以更新凭据

生成或计数请求在首个输出前收到上游 `401` 时，网关优先复用该账号并发续期得到的新访问令牌，否则按刷新租约和退避策略尝试续期。仅在取得不同且可用的访问令牌、请求仍允许安全重放时，才在原账号重试一次。恢复失败或再次被拒绝时沿用原有换号与错误返回策略。API Key 和账号探测不触发这项恢复

[CPR 账号文件](#cpr-账号文件)的 OAuth 条目必须提供非空 `credentials.refreshToken`。导入时用它换取新 AT，重新验证 Google 身份和权限，套餐由上游重新发现。重复凭据或重复 Google 账号会被拒绝。未设置 `label` 时使用已验证的邮箱展示

刷新目录或额度时，网关通过 Cloud Code 的 `loadCodeAssist` 查询当前账号项目。资源服务使用 `https://daily-cloudcode-pa.googleapis.com` 的 `v1internal` 和 `https://aicode.googleapis.com` 的 `v1alpha`

| 账号情况 | 模型与额度 | 推理 |
| --- | --- | --- |
| 已分配项目 | 按项目调用 `fetchAvailableModels` 和 `retrieveUserQuotaSummary`，逐模型额度来自目录的 `quotaInfo` | 默认使用 Cloud Code。启用 `enable-inference-traffic-migration` 且取得许可证时使用 AICode |
| 未分配项目 | AICode 的 `fetchConfig.availableExperiences` 排除已禁用条目，额度取 `fetchQuotaStatus` | 使用 AICode，网关不代为开通项目或发布无项目的 Cloud Code 目录 |

项目账号从 AICode 的 `fetchConfig.experimentConfig.experimentFlags` 读取迁移开关。`use-aicode-mendel` 明确关闭或配置服务暂时不可用时，改查 Cloud Code 的 `listExperiments`。两边都暂时不可用时使用 Cloud Code。账号拒绝和身份验证失败照常处理

一个账号只发布一份目录，后台比对开关不增加可用模型。推理沿用上次成功刷新时的选路结果。项目账号在 AICode 返回 HTTP 403 且明确报告 `ACCESS_TOKEN_SCOPE_INSUFFICIENT` 时，可在交付响应前改用 Cloud Code，同一连接池身份下暂停 AICode 五分钟。普通 404、超时或已经开始交付的流不会触发跨通道重发

项目账号的 `planType` 优先取 `paidTier.id`，其次取 `currentTier.id`，展示名取付费套餐的 `description`。启用 `use-aicode-fetch-licenses`、启用推理迁移或未分配项目时，套餐查询使用 `fetchLicenses.licenses` 首项的 `userTier` 和 `tierDisplayName`。缺少展示名时保持未知，不从 Google One 订阅或套餐 ID 推断权益

`quota.windows` 返回上游模型组的 5 小时与周额度、已用百分比及重置时间，同组窗口共享 `limitId`，`accountWide` 为 `false`。`modelIds` 列出已确认归属的上游模型 ID，无法确认时返回空数组。仅含说明、没有 `buckets` 的分组不产生额度窗口。AICode 已返回额度桶中的比例省略或为 null 时按零处理，未返回的模型额度保持未知。Cloud Code 按分组明列的模型名称匹配目录，AICode 使用已确认的额度桶标识和同次目录的 `modelProvider` 归属实际体验。

网关按各窗口重置时间与时长汇总本地请求的 `localUsage`。上一期已到期时，新窗口从上次重置点和本期起点中较晚的时间开始统计。首次观测到满额或未到期就从部分消耗恢复满额时，以上游完整额度查询的采样时间为界。连续满额不会反复清零，重置后的新请求即使使用率显示为 0% 也会计入。有效窗口内无匹配请求时总 Token 为 0，分组、模型提供方或窗口边界无法确认、窗口已到期且尚无新快照时省略 `localUsage`。账号 `usage` 单独返回近一周的本地用量，分组窗口不参与整号周/月容量预测

上游实际请求触发分组额度拒绝后，同组各窗口在限制期间返回 RFC3339 截止时间 `groupDeniedUntil` 和部署时区的 `groupDeniedUntilDisplay`。窗口百分比、重置时间与分组拒绝分别展示，其他组可用时账号仍可正常调度

#### OpenAI Codex OAuth 错误

令牌刷新接口返回 `refresh_token_expired`、`refresh_token_reused` 或 `refresh_token_invalidated` 时，需重新授权。
手动刷新和仅用 refresh token 的同步导入返回 `400`，保留已有凭据。
后台续期遇到这三个错误码会将当前凭据标记为过期，停止自动重试。
遇到其他 `401` 时，后台按退避策略重试，恢复期限为访问令牌到期后两小时

OpenAI 授权码交换与令牌刷新请求的连接超时为 30 秒，单次上游请求总超时为 60 秒

- 授权码交换未能建立连接时返回 `503`，提示区分连接超时与其他连接失败
- 无法确认发送结果或未完整接收响应时返回 `502` 且 `outcome: "unknown"`，应先核对账号状态，不立即重复提交授权码
- 代理出口探测成功不代表 OpenAI 授权端点可达

### OpenAI 身份、额度与状态

- 第三方 OAuth 文件导入接受 camelCase 与 snake_case 的三个 token 字段，CPR 文件使用
  `accessToken`、`refreshToken`、`idToken`，不接受含义模糊的 `token`。
  仅有 refresh token 时先换取 access token
- 普通 OAuth 的身份补全复用官方 `token_data.rs::parse_chatgpt_jwt_claims`：优先解析 `idToken`，缺失字段再由
  `accessToken` 补齐；`email` 优先 JWT 顶层值、其次 `https://api.openai.com/profile.email`，用户 ID
  优先 `chatgpt_user_id`、其次 `user_id`。该路径不调用 `whoami`，也不信任导入文档顶层的
  `userId/accountId`
- `at-` 开头的 Codex Personal Access Token（PAT）可直接粘贴到现有 **AT 导入** 入口，或使用
  `{"accessToken":"at-..."}` JSON；也接受官方 `auth.json` 的 `personal_access_token` 字段
  （兼容 `personalAccessToken`）。导入时向 OpenAI auth 的
  `/api/accounts/v1/user-auth-credential/whoami` 验证令牌，请求使用全局客户端身份、Bearer 和默认的 `Accept: */*`。
  响应中的用户 ID、账号 ID、套餐和 `chatgpt_account_is_fedramp` 必填，`email` 可缺失。
  FedRAMP 标记随凭据保存，账号文件不导出该标记，重新导入时再次验证。旧版导入的 FedRAMP PAT 需重新导入才能补齐标记。
  不从导入文件的身份字段或附带的 ID token 回退补齐。验证失败不导入，接口区分提示
  PAT 格式无效、被上游拒绝、验证服务不可用和身份响应无效，不回显令牌或原始上游响应。
  PAT 不保存附带的 refresh token、ID token 或推测的过期时间，不参加 OAuth RT 刷新；
  失效后需取得新 PAT 再导入

#### 授权、重新授权与令牌轮换

- 首次 Codex OAuth 保留回调 `state`、PKCE 与官方 token exchange，并持久化 `idToken`、`accessToken`、
  `refreshToken`。刷新响应中的三个 token 字段均按官方语义独立轮换：返回新值时替换，省略时分别保留
  现值。回调地址只承载 `code`/`state`，不以 host/path 形式作为拒绝条件
- 授权码交换使用表单，不附加 `User-Agent`、`originator` 或模型版本头。令牌续期使用全局客户端身份，
  JSON 正文中的 `refresh_reason` 在手动刷新和仅凭 refresh token 导入时为 `forced`，按到期时间自动续期时为
  `proactive_expiry`。上游拒绝令牌后，如果本地到期时间已提前至 JWT 的 `exp` 之前，自动续期使用 `unauthorized_recovery`
- OpenAI Codex OAuth 重新授权允许登录另一个上游账号。保留本地账号 ID、名称和调度设置，按新授权更新令牌、
  上游用户与工作区 ID、邮箱和套餐。同一用户和工作区保留最近的额度快照，后台查询成功后按上游窗口更新。
  用户或工作区变更时清除原身份的额度快照和耗尽状态。
  无法识别新用户或新身份已绑定其他记录时，原账号保持不变
- Codex OAuth 账号文件导入和授权完成（包括重新授权）在 credential 提交后后台尝试一次额度观测，不等待
  观测完成才返回成功。观测失败只记录告警，不回滚已提交的账号；手工或后台 RT 刷新只更新 token，
  不隐式等同于手工额度刷新，也不更新既有账号资料或 OAuth principal。xAI 导入与 OAuth complete
  使用相同的提交后观察流程
- 同一 OAuth flow 不能并发完成；账号事务提交成功后保留可重试读取的完成结果。
  失败会释放流程占用，但上游 authorization code 通常只能交换一次；已完成 token exchange 而未提交账号时应重新创建 OAuth flow

#### 额度刷新与恢复条件

- `GET /api/admin/accounts/quota` 只读取最后一次落库快照。`POST /api/admin/accounts/quota/refresh` 在 `capabilities.quotaRefresh` 为 `false` 时返回 `400`，不会请求上游。access token 已过期时，先刷新凭据或重新授权
- Codex 正常账号开启长周期通用桶预热后，空闲期间也会复查额度，条件见[额度桶与预热](#额度桶与预热)
- Codex 账号额度耗尽后，手动或后台刷新确认套餐变更时，若上游明确返回 `allowed=true`，且至少返回一个通用窗口，
  所有返回的通用窗口都有使用率且未触顶，即可解除旧套餐的限制，无需等待旧窗口重置。
  套餐别名、同一套餐的泛称与细分名称切换、无法识别的套餐均不能证明套餐变更。
  只更新套餐但缺少用量时不能提前解除限制，后续刷新可继续确认。新套餐也已耗尽时，按新套餐的窗口复核
- Codex 已耗尽账号首次可复核，在 `resetAt` 尚未到达或未知时按 30 分钟间隔兜底，也可发现
  官方提前重置。到达最早未恢复窗口的 `resetAt` 后，先等待 10 秒传播余量，再在下一轮后台检查
  复核；reset 后前 5 分钟最小查询间隔为 30 秒，之后仍耗尽则改为 5 分钟。正常账号有非零用量或触顶窗口时，仍在
  `resetAt + 2 分钟` 后复核，未更新则按 30 分钟间隔重试。后台每 30 秒检查条件，实际恢复时间还受
  排队、查询耗时和上游传播影响。查询失败也遵守间隔。未确认套餐变更且无可用点数时，到期前仍按原窗口证据恢复。
  已确认耗尽的窗口全部到期后，新查询明确 `allowed=true` 可解除限制，即使用量仍为 100%。换套餐后也适用此规则。
  若 `usage_limit_reached` 给出 `limit_window_minutes` 且唯一对应一个通用窗口，按该窗口复核，同时保留其他已触顶窗口。
  错误未给出 `resets_at` 时，采用该窗口已知的重置时间；具名额度桶的时长不用于识别通用窗口。
  若仍无法归属窗口且没有窗口明确触顶，按错误给出的未来重置时间复核。
  到期后的查询须明确放行，覆盖此前已知的通用窗口，并且每个通用窗口都有未触顶的使用率。
  未知或早于本次拒绝的重置时间仍按窗口证据复核，到期本身不会解除限制或将展示用量归零。
  上游明确放行时，连续两次查询都有该窗口的使用率且未触顶，即可解除该窗口，即使重置时间持续向后移动
- 账号仍待恢复时，窗口展示最近观测的使用率，缺失时为 `null`。仅将已明确触顶的窗口展示为 100%

#### 停用、恢复与状态判断

- 账号 `enabled` 控制是否参与请求调度，不控制 OAuth 凭据续期。Codex、xAI 与 Antigravity 的停用账号仍按各自刷新
  策略维护 Token；刷新结果更新凭据状态，但不会启用调度。停用的 OpenAI 与 xAI OAuth 账号仍按各自策略查询额度。
  无 refresh token 或凭据已进入失效、无效、封禁状态的账号不参加后台自动续期
- `POST /api/admin/accounts/recover` 对停用账号只将 `enabled` 改为 `true`，保留已有额度快照、凭据、错误和 Redis
  cooldown；启用后仍按这些事实投影状态，不会把已有错误或耗尽改成正常。对已启用账号则执行强制恢复：
  清除 Redis cooldown 和已保存的额度/错误，恢复为可调度 credential。两条路径均不访问上游；强制恢复
  不验证上游账号是否已经恢复，下一次真实请求仍可重新写入失败事实
- 成功额度观测会 revision-fenced 写入 quota；明确 `Allowed` 投影为 `normal`，明确耗尽投影为
  `quota_exhausted`。额度观测不会清除凭据过期、无效或封禁事实；这些事实统一投影为 `error`，并由
  `errorReason` 区分。OpenAI 额度查询返回 `401 token_revoked` 时，当前访问令牌立即按过期处理，
  已启用账号投影为 `error`，已有 refresh token 仍可续期。取得新访问令牌后按已有额度事实显示状态。
  其他额度 401/403 保留原状态，refresh token 是否永久失效由 OAuth 续期结果判断。
  模型请求收到 401 时，有 refresh token 且访问令牌未到期的 OAuth 账号同样先续期，
  新令牌在成功请求前再次被拒才记为凭据过期
- xAI 额度百分比取自 `creditUsagePercent`，缺失时为未知。
  预付余额保留上游账本符号，非零余额及剩余按量额度可独立证明可用；窗口已过期或缺少可用证据时，
  不凭旧快照恢复账号
- 正常 Responses 请求会解析上游响应的 rate-limit headers，合并进同一 quota 快照并同步状态。Free、
  K12 等套餐均按此规则同步

### 周/月额度预测

`GET /api/admin/accounts/quota-forecast?accountId=...` 使用管理员鉴权。当前支持 OpenAI 和 xAI 的 OAuth 账号。
`capabilities.quotaForecast` 为 `false` 时返回 `400`，支持预测但样本不足时正常返回各周期的不可用原因

查询预测不刷新上游额度。需要重新观测且 `capabilities.quotaRefresh` 为 `true` 时，先调用 `POST /api/admin/accounts/quota/refresh`，再查询预测

响应包含 `accountId`、`generatedAt` 和 `forecasts`（`weekly`、`monthly`）：

- `targetDays`、`extrapolated`：对应周期存在真实账号级窗口时采用实际时长；缺少对应窗口时，使用
  可统计的周/月窗口按 7/30 天折算，明确标记 `extrapolated: true`。不把短期限流或模型专属桶当作账号容量
- `estimatedTokens` / `estimatedUsd` 及对应 `*Display`：本周期已记录用量加预计剩余量，
  公式为 `(本周期已记录用量 + 样本用量 × (100 - usedPercent) / sampledPercent) × 目标窗口秒数 / 源窗口秒数`。
  真实周期由上游额度重置边界定义，不按自然周/月累计；只有折算结果才乘以目标与源窗口的时长比
- `source`：源窗口名称 `label`、已用比例 `usedPercent` / `usedPercentDisplay`、
  额度观测时间 `observedAt` / `observedAtDisplay`、用于过期检查的 `resetAt`，以及本周期累计
  已记录的 `tokensDisplay` / `usdDisplay`。`source: null` 表示没有可选的源窗口。
  `observedAt` 表示额度观测时间，与本次查询的 `generatedAt` 不同
- `unavailableReason`：不能估算时的说明，正常为 `null`。有效进度少于 5 个百分点不预测；
  `lowSample` 表示有效进度不足 10 个百分点，或增量采样少于 2 个完整段，仅是质量提示，不承诺精度。
  `incompleteCost` / `incompleteTokens` 仅提示费用 / Token 记录存在缺口，不阻断已有数据的预测。
  Token 使用已记录的正数用量，费用使用已知的有效 USD 金额；对应数据完全缺失时该项为 `null`，
  两项均不可估算时才返回无可用数据的说明。明确记录的零 USD 仍可估算为零，未知费用不能当成零。
  不按请求数量补齐未知消耗；漏记、失败或缺少计量可能使估算偏低，不代表完整账单或真实剩余额度

`sampledPercent` 是公式中的有效额度进度（百分点），不是时间进度或响应字段

样本仅使用当前额度窗口内、账号加入后开始且截至观测时间已完整交付的请求，缓存命中不重复计入输入。
请求记录含点数标记时，其 Token 和等价费用仍计入账号用量，订阅周期累计和预测样本的用量均排除该笔消耗。响应中的额度读数仍可用于采样

重置或套餐变化后重新积累有效进度，中途加入的账号可在新基线后采样。单条历史读数的重置时间偏移不会截断已记录用量。疑似跨周期且仍待确认时，接口保留来源用量并暂停估算，详见[额度预测架构](architecture.md#额度预测)

预测不参与调度或账单结算，站外消耗、日志清理、异步延迟、未成功交付的上游消耗和模型组合变化均可能造成误差

等价 USD 费用不是订阅价格或额度承诺，30 天折算不是自然月额度，记录覆盖率也不代表预测准确率

### Codex 账号辅助请求

额度刷新、重置卡查询与消费、个人资料统计和订阅查询使用 [OpenAI 全局客户端身份](#openai-上游客户端身份)。
Bearer、账号头、设备 ID 和出站代理来自同一账号快照。OAuth 令牌或 PAT 验证结果声明 FedRAMP 时附加 `x-openai-fedramp: true`。
点数余额随额度响应的 `credits` 返回，不额外发起请求。

- Desktop 使用与[语音听写](#语音听写)相同的浏览器身份，并发送 `originator`、`x-openai-web-frontend: codex_webview`、`x-openai-codex-window-type: electron` 和 `OAI-Language: en`。
  `oai-did` 取该账号持久化的安装 ID。已知桌面版本时附加 `x-openai-codex-desktop-version`，版本非 `0.0.0` 时另带 `x-openai-codex-desktop-build-flavor: prod`。
  仅额度请求附加 `OAI-App-Brand: chatgpt` 和 `x-openai-codex-pricing-chooser: 1`。
- CLI 使用 Core 账号请求的 UA 和认证头，省略 `originator`、模型 `version` 和桌面专用头。完整自定义 UA 保留原文，按解析出的客户端类型选择上述规则。

登录设备查询和登出沿用 Desktop 的 WebView 请求头。订阅请求保留 `account_id` 查询参数，不单独设置 `Origin`、`Referer` 或 `Accept`。
桌面端请求头参考 Desktop `26.1215.41732` 的 CodexRequest 和宿主转发逻辑。网关不向上游发送内部 `X-OpenAI-Attach-Auth` 指令。

macOS、Windows 和 Linux 的 Desktop 自动预设按[所选发布版本](#版本选择与自动更新)生成听写和账号请求的浏览器 UA、`sec-ch-ua`、`sec-ch-ua-mobile` 和 `sec-ch-ua-platform`。滞后档位使用对应版本的 Chromium。浏览器 UA 采用 Chromium 的固定平台字符串，arm64 下也可能显示 Intel 或 x64。

固定版本、缺少 Chromium 版本或自定义系统类型与所选平台不符时，Desktop 使用稳定桌面 UA，省略这三个浏览器头。CLI 使用自身的 UA，不附加浏览器头。完整自定义 UA 保留原文。模型请求和原生下载各自使用原有的 UA 规则。

ChatGPT Estuary 头像下载使用稳定桌面 UA、`originator`、当前账号的认证头与 FedRAMP 路由，省略 WebView 专用头和设备 ID。
Auth0 公共头像下载不携带账号凭据、Cookie 或路由标记。

OAuth 账号的额度、个人资料、订阅、登录设备与重置卡请求先使用 `openai.api.base_url`。自定义上游明确返回 HTTP 404 时，
仅回退一次到官方账号接口，沿用当前账号凭据与出站代理；其他状态码、解析错误或传输失败不触发回退。
部署者需允许账号请求访问官方端点；回退不绕过账号出站代理，也不保证官方可达。
回退后的响应或错误作为最终结果，不以原来的 404 覆盖。重置卡消费回退复用原始请求体和幂等键，
传输失败仍按消费结果不明确处理。API Key 账号不会因此获得 OAuth 账号能力，也不会改变推理请求的目标地址

### 登录设备

账号能力 `devices` 仅对 OpenAI OAuth 账号启用。额度卡片中的设备图标打开弹窗时才查询，不预取或定时刷新。
接口使用管理鉴权，响应禁止缓存；上游会话 ID 留在 Provider 内，页面只收到按账号隔离的 SHA-256 标识。

`GET /api/admin/accounts/devices?accountId=...` 返回 `version`、`devices`、
`checkedAt` 和 `checkedAtDisplay`。每台设备包含 `id`、`name`、`platform`、`apps`、`current`、
`credentialSession`、`trusted`、`canSignOut`、`location`、`signedInAt` 和 `signedInAtDisplay`。
当前设备以上游 `is_current_device` 为准；令牌的 `session_id` 仅用于额外保护，不用未验证 claims 授权操作。
分页、重复或非法会话 ID、缺少当前设备标记等响应会使查询失败，不猜测或补齐设备列表。

缺少上游工作区 ID 时，查询、单台登出和全部登出均使用现有访问令牌，省略 `ChatGPT-Account-Id` 请求头。

`POST /api/admin/accounts/devices/sign-out` 始终携带本次列表的 `version`：

- `scope: "one"` 同时携带 `deviceId`。操作前重新查询并按哈希匹配，禁止单独登出当前设备或凭据所属会话，操作后再次查询确认
- `scope: "all"` 必须携带 `confirmed: true`，前端使用应用内二次确认。一次调用官方 `POST /backend-api/accounts/logout_all`，不逐台撤销，也不在之后使用可能失效的令牌查询

返回 `completed`（仅单台登出经查询确认后为 1，其余为 0）、`allRequested`（上游已接受全局登出）以及可空的
`problem` 对象。`/problems/provider/device-credential-expired` 表示上游返回 401，`/problems/provider/device-account-changed` 表示账号已变更。
单台登出不改变账号状态。上游接受全局登出后，CPR 立即将本次操作使用的访问令牌标为过期，已启用账号显示 `error`，原因为 `access_token_expired`，需重新授权。
若凭据已变更或状态写入失败，`allRequested` 仍为 `true`，同时返回 `problem`，不重放登出。
全局登出在上游最多需要 30 分钟生效。[官方设备管理说明](https://help.openai.com/en/articles/20001257-managing-active-sessions-in-chatgpt)指出列表不包含 Codex CLI 会话。

端点和客户端头参考本机 Desktop `26.1218.51550` 的 Security → CodexRequest → 主进程 HTTP fetch 调用链：
设备列表使用 `GET /backend-api/accounts/sessions`，单台使用 `POST /backend-api/accounts/sessions/revoke`，请求体为 `{ session_id }`。
登录设备始终使用[桌面端的 WebView 请求头](#codex-账号辅助请求)，UA 沿用全局客户端身份。收到 401 后不会自动刷新凭据并重试。

### 账号个人信息

`GET /api/admin/accounts/personal-info?accountId=...` 使用[管理鉴权](#管理接口)，提供支持相应能力的账号资料或订阅信息。后端并发读取资料统计与订阅，
一次返回；每次请求均重新查询，不刷新 credential，不读取本地 usage/billing 记录，也不缓存或估算统计结果。
查询沿用上述 OpenAI 404 路由回退

响应包含：

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `profile` | object 或 null | 官方个人资料、累计统计与活动洞察；查询失败为 null |
| `profileError` | Problem 或 null | 资料查询失败时的结构化错误；成功为 null |
| `subscription` | object 或 null | 当前绑定账号的订阅周期；无可用周期或查询失败为 null |

两部分的查询结果独立：资料失败时仍返回可用订阅，订阅失败时仍返回资料。账号不存在、查询参数不合法或
管理鉴权失败时，返回标准错误；请求期间账号身份或 credential revision 改变时拒绝整份结果

#### 官方资料与累计统计

`profile` 包含：

- `displayName`、`username`、`imageUrl`：官方账号资料
- `summary`：累计文本 Token、单日峰值 Token、最长任务时长、当前连续天数和最长连续天数
- `dailyUsage`：按日期返回的 Token 活动
- `activityInsights`：快速模式占比、上游原样返回的推理强度及占比、Skill 探索/使用数、聊天总数，
  以及插件与 Skill 调用排行

官方未返回的字段保持 `null`，不使用本地数据补齐；`hasStatsError: true` 表示账号资料可用，但官方统计
部分不可用。access token 已过期或官方返回 401 时，通过 `profileError` 提示先刷新 credential 或重新授权

#### 订阅信息

`GET /api/admin/accounts/subscription?accountId=...` 使用管理鉴权，每次只查询订阅，不同时读取个人资料。
可选 `expectedProxyId` 只检查账号现有绑定，不能用于更换出口。发送前发现绑定不符、代理停用、账号身份变化或凭据版本冲突时返回 409，不发起订阅请求

独立查询在有套餐或有效周期结束时间时返回下表的对象，否则为 `null`。
有套餐但没有可用的结束时间时仍可读取付款状态，`expiresAt` 与 `expiresAtDisplay` 均为 `null`。
`personal-info` 的 `subscription` 仅在有有效结束时间时返回对象

OpenAI 使用当前凭据、绑定的上游账号 ID 和账号出站代理访问 `/backend-api/subscriptions?account_id=...`，
不枚举其他账号。两个管理接口均不返回上游订阅 ID 或原始响应。各时间字段按[页面时间合同](#页面时间合同)提供对应的 `Display` 字段

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `planType` | string 或 null | 上游套餐标识 |
| `isActive` | boolean 或 null | 订阅是否生效 |
| `isDelinquent` | boolean 或 null | 付款是否逾期，与订阅生效状态分别读取 |
| `delinquentSince` | RFC 3339 字符串或 null | 上游返回的逾期开始时间 |
| `graceEndsAt` | RFC 3339 字符串或 null | 上游返回的宽限截止时间，不单凭时间推断是否逾期 |
| `startsAt` | RFC 3339 字符串或 null | 上游本期开始时间 |
| `expiresAt` | RFC 3339 字符串或 null | 上游本期结束时间，不代表自动续费账号最终失效 |
| `willRenew` | boolean 或 null | 自动续费状态；未知不推断为 false |
| `billingPeriod` | string 或 null | 上游计费周期标识 |
| `billingCurrency` | string 或 null | 上游计费币种 |
| `observedAt` | RFC 3339 字符串 | 本次查询时间 |

订阅不写入额度快照或数据库，不参与账号状态或调度。OpenAI 查询含 404 回退共用最多 5 秒预算，响应最多 64 KiB。
上游返回的账号标识不符，或请求期间账号身份或凭据版本变化时丢弃结果。无可用数据时返回未知，不据此标记免费、过期或禁用

### 主动额度重置卡

`GET /api/admin/accounts/reset-credits?accountId=...` 每次都查询对应 Provider，不用本地计划代替库存。
当前由 OpenAI Provider 为 OAuth 账号提供，账号视图分别以 `resetCredits` 和
`consumeResetCredit` 表示查询和消费能力

查询响应：

```json
{
  "availableCount": 1,
  "credits": [{
    "id": "credit_...",
    "status": "available",
    "title": "...",
    "expiresAt": "2026-08-31T12:00:00Z",
    "resetType": "..."
  }]
}
```

#### 消费与结果确认

消费请求的 `redeemRequestId` 必须是小写、带连字符的 canonical UUIDv4；`creditId` 可省略，由上游选择
可用卡。一次请求发出后若传输结果不明确，重试必须复用完全相同的 `redeemRequestId`、`creditId` 和
账号。服务按账号协调消费，并在 credential 需要刷新时以同一命令重试一次；它不会对不明
结果自动创建新消费

手动消费、自动用卡和自动用卡开关共用跨实例的账号锁。账号正在处理其他用卡操作时，手动消费和开关变更返回 `409`，自动任务跳过本轮。查询仍可返回上游库存，未取得锁时不会改写本地计划。锁会话不可用时停止发起新的消费

若服务无法确认不可逆消费是否完成，返回 HTTP 502 且 `outcome: "unknown"`；客户端应先刷新卡片与额度状态，
并在确需重试时复用原 `redeemRequestId`。明确的上游 HTTP 拒绝仍使用 `502`，不会误标为结果未知

```json
{
  "accountId": "acct_...",
  "creditId": "credit_...",
  "redeemRequestId": "8fbf302d-11df-4bd5-82e4-08e4b3df7874"
}
```

消费响应只返回上游结果 `code` 和可选 `credit`。消费端确认成功后应重新 GET 卡片列表，并显式调用
`POST /api/admin/accounts/quota/refresh` 回读上游额度；未提供 `quotaRefresh` 能力时不发起该查询。
不得因为消费成功直接改写本地 `resetAt` 或解除冻结。xAI 不支持该能力

消费期间账号身份或凭据版本变化时返回结果未知，不将旧结果套用到新绑定账号

#### 自动使用与触发条件

自动使用通过 `/api/admin/accounts/reset-credits/automation` 按账号开启，默认关闭；账号本身停用时暂停执行。
GET 和 POST 均返回 `enabled`、`leadMinutes`、`alsoOnExpiry`、`weeklyTriggerRemainingPercent`、`nextDiscoveryAtDisplay`、`nextConsumeAtDisplay`、`lastResult`，
时间展示沿用部署时区，无计划时为 `null`。运行设置 `resetCreditLeadMinutes` 默认 10，范围 1～1440 分钟

更新运行设置时必须同时提交两个布尔值 `resetCreditOnLowWeeklyQuota` 和 `resetCreditAlsoOnExpiry`。只有前者为 `true` 时，后者才能为 `true`。设置对已开启自动使用的账号生效。三种模式共用可选的剩余周额度上限 `resetCreditMaxWeeklyRemainingPercent`（整数 0～100），只认账号级周窗口，不采用短期、月度或模型专属额度：

| 模式 | 按周额度 / 同时临期 | 触发条件 | 上限留空 |
| --- | --- | --- | --- |
| 临期（默认） | `false` / `false` | 进入卡片到期提前窗口；设置上限时还须确认剩余周额度不高于上限 | 临期使用不限制额度 |
| 周额度 | `true` / `false` | 周额度已有消耗且剩余比例不高于上限，优先使用最早到期的有效卡片；仅临期不会触发 | 周额度耗尽时使用 |
| 混合触发 | `true` / `true` | 满足按周额度使用条件，或到达卡片的临期用卡时间。临期时不受周额度上限限制 | 周额度耗尽或临期时使用 |

选择「混合触发」时，`alsoOnExpiry` 为 `true`，同时返回周额度上限与已知的临期计划。两项同时满足时每轮只尝试一张卡。等待周额度恢复期间仍可按临期计划用卡。
周额度模式下，`weeklyTriggerRemainingPercent` 返回生效的上限（留空为 0），`nextConsumeAtDisplay` 为 `null`；临期模式下该上限投影为 `null`，`nextConsumeAtDisplay` 显示计划时间。手动使用不受模式与上限限制

开启后在一分钟内错峰执行首次发现，此后按部署时区每天随机发现一次，普通发现失败也等待下一日。
临期模式在提前窗口内错峰执行；周额度模式在有卡且本地快照达线时刷新上游周额度核实。所有模式消费前均重新查询卡片，按复查后的到期时间判断是否临期。已在其他地方使用或已到期的卡片
会移出计划，查询失败不直接消费。上游返回 `already_redeemed` 后结束该次操作，不切换另一张卡重试。
无卡片 ID 或到期时间时不自动消费；每天发现一次可能错过两次发现之间发放并到期的卡片

`lastResult` 的 `pending` 表示消费结果待确认；重试沿用已持久化的幂等键，重启或关闭再开启也不换键。
`expired_unknown` 表示未确认操作的卡片已经到期，停止重试；`reset`、`already_redeemed` 表示对应终态，
`discovery_failed` 表示最近查询失败，`not_redeemed` 表示上游明确未完成消费。
`weekly_quota_above_threshold` 表示剩余周额度高于上限，`weekly_quota_unavailable` 表示暂时无法确认周额度；
`nothing_to_reset` 表示当前没有可重置窗口，这三种状态均保留卡片并稍后重查，其中 `nothing_to_reset` 的下一次消费使用新幂等键。
`awaiting_weekly_recovery` 表示已确认用卡，等待消费后更新的周额度回到上限以上或满额，再允许下一次按周额度使用。

自动用卡返回 `reset` 或 `already_redeemed` 后立即刷新上游额度。若刷新失败、快照仍旧或周额度尚未恢复，网关在确认用卡后的第 10、30、60、120 秒安排复查，随后每 5 分钟复查一次。实际执行时间受后台扫描和排队影响，错过的检查不补发。

即使用完最后一张卡，复查也会继续。仅临期模式下，剩余周额度大于 0% 即满足余量条件。所有模式都要求用卡后取得新快照。如果周窗口仍需[再次确认恢复](#额度刷新与恢复条件)，即使余量达标也会继续复查。其他窗口单独耗尽不延长周额度复查。复查不会重放消费请求，混合触发的独立临期计划仍然有效。
结果未知的未决操作继续使用原幂等键确认，不重新应用周额度上限；自动操作未决且对应卡片尚未到期时，手动消费返回 `409`

## 6. 账号分组

分组可跨 Provider，账号可入多组。详情和完整列表含 `modelAccess`、`fastMode` 及[功能权限](#分组功能权限)。创建省略取默认值，更新省略或传 `null` 保留原值

| 方法 | 路由 | 主要 query/body | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/account-groups` | `page`、`pageSize`、`search`、`enabled` | 分页查询分组；返回账号可用性、并发槽位（Redis 不可用时 `usedSlots=null`）及成功请求 USD 用量 |
| `GET` | `/api/admin/account-groups/options` | `page`、`pageSize`、`search`、`enabled` | 分页查询分组选择项；item 仅返回 `id`、`name`、`color`、`enabled` |
| `GET` | `/api/admin/account-groups/models` | `id` | 返回内置成员候选模型 `{ models: [{ id, label }] }`，按模型 ID 去重 |
| `POST` | `/api/admin/account-groups/create` | `{ name, description, color, modelAccess?, fastMode?, allowImageGeneration?, allowSubagents?, allowSound?, allowVideoUnderstanding?, allowLive?, allowTranscription? }` | 创建空分组；`color` 严格为 `#RRGGBBAA`，返回时统一大写 |
| `POST` | `/api/admin/account-groups/update` | `{ id, name, description, color, modelAccess?, fastMode?, allowImageGeneration?, allowSubagents?, allowSound?, allowVideoUnderstanding?, allowLive?, allowTranscription? }` | 更新分组信息和请求权限 |
| `POST` | `/api/admin/account-groups/enable` | `{ id }` | 启用 |
| `POST` | `/api/admin/account-groups/disable` | `{ id }` | 禁用；已绑定 Key 保持受限，不回退到全部账号 |
| `POST` | `/api/admin/account-groups/delete` | `string[]`，1–1,000 个不同 ID | 按[逐项结果](#批量添加测试与删除)返回，成功项为 `{ configRevision }`。引用冲突项的 `problem.status` 为 409，按插件托管、Key 引用、插件账号关联的顺序提示首个原因，不返回插件成员信息。保留该组，继续处理其余组 |

- **写入**　返回 `{ id, record, configRevision }`。删除或提交后展示数据暂不可用时 `record` 为 `null`，可重查列表
- **列表**　两类均返回 `{ items, page, configRevision }`。完整项的 `memberCount` 和按平台汇总的 `providerCounts` 只统计内置账号，`clientKeyCount` 为关联密钥数。按账号列表 `groupId` 查内置成员。成员数为零不代表可以删除
- **容量**　仅统计内置成员的普通池。`capacity.totalSlots` 为 `number | null`，`null` 表示有可用成员继承无限并发，`0` 表示无可用槽位。`capacity.usedSlots` 为实际在途数，Redis 不可用时为 `null`
- **费用**　按当前内置成员实际完成的请求汇总，不按 Key 分摊。同一账号计入所属各组，调整后重算留存窗口

### 分组模型范围

`modelAccess` 复用账号的模型规则。默认 `{"mode":"all","models":[]}` 允许成员账号原本可以使用的模型。
`allowlist` 和 `denylist` 使用区分大小写的完整模型 ID。可以提交成员账号目录内外的 ID。分组与[账号模型限制](#账号模型限制)分别保存，两者均须允许本次模型。
Key 绑定多个组时，按模型分别合并启用组中的合格账号。例如两个组分别允许 X 和 Y，X 请求只能使用允许 X 的组内账号。

### 服务档位

`fastMode` 默认跟随客户端。每次选定账号后，只合并当前 Key 绑定、已启用、包含该账号且允许本次上游模型的分组策略。
其他账号的分组、停用分组和不允许该模型的分组不参与。同一账号命中多个有效分组时，优先级依次为 `disabled`、`enabled`、`ultrafast`、`default`。未绑定分组的 Key 跟随客户端

| 值 | OpenAI Responses 顶层 `service_tier` |
| --- | --- |
| `default` | 保留客户端档位 |
| `disabled` | 将 `priority`、`fast`、`ultrafast` 降至 `default`，保留其他档位 |
| `enabled` | 强制使用 `priority`，不支持时回退到标准档 |
| `ultrafast` | 强制使用 `ultrafast`，不支持时依次回退到 `priority`、标准档 |

档位支持以所选账号对本次上游模型的目录声明为准。快速和超快速均覆盖客户端档位，包括显式传入的 `default` 和 `null`。回退到标准档时，已有 `service_tier` 则改为 `default`，未携带则不添加。
OAuth 和 Responses API Key 共用上述档位规则，出站兼容层不额外删除原生 Responses 的 `auto/default`。
宿主策略在 request 中间件之后应用，形成 attempt 输入基线；attempt 中间件继续改写档位时，以改写后的实际发送值为准。
HTTP 和每个 WebSocket `response.create` 均冻结请求开始时的分组配置，重试按实际选中的账号和上游模型计算策略。
HTTP 请求头及新建 WS 的握手提示按当时的最终出站档位构造；复用 WS 时不重发握手头，
每个 `response.create` 仍独立应用档位策略，请求档位统计与本地费用估算使用各帧的最终出站档位

### 分组功能权限

六项开关各自默认为 `true`。未绑定分组的 Client Key 不受这些开关限制。绑定分组后，只从符合请求条件的启用分组中选号。
同一分组须包含该账号、允许请求所需的全部功能，并在请求指定模型时允许该模型。账号自身的模型限制、套餐、额度和上游权限仍然生效。

例如，同一把 Key 绑定图像组和声音组。图像组只含 A，允许生图、关闭 Sound。声音组只含 B，允许 Sound、关闭生图。
生图只走 A，Sound 只走 B。B 不可用时，Sound 请求失败，重试也不会改用 A。多个组都允许该功能时，在合格账号中按调度策略选号

以下错误码适用于请求已路由到 OpenAI 的情况。若绑定的分组没有可用的 OpenAI 账号，请求可能先返回 `503 no_available_provider`

| 开关 | 没有启用的绑定分组允许该功能时的行为 |
| --- | --- |
| `allowSound` | 隐藏 [Sound 工具](#sound-声音生成)，调用、创建文件和确认上传返回 `403 sound_disabled` |
| `allowVideoUnderstanding` | 隐藏[视频工具](#视频直传与读取)，调用、创建文件和确认上传返回 `403 video_understanding_disabled` |
| `allowTranscription` | [语音听写](#语音听写)返回 `403 transcription_disabled` |
| `allowLive` | [创建通话](#codex-live-语音通话)返回 `403 live_disabled`，重新连接返回 `403 realtime_call_scope_mismatch`。已连接的通话可继续或挂断 |

MCP 握手和工具发现不依赖模型黑白名单。两类工具均禁用时，成功的 `tools/list` 返回空列表。
媒体文件按创建时的连接器检查权限，未指定连接器时按视频处理。文件绑定了 `codex_model` 时还要通过模型限制

`allowImageGeneration` 覆盖 Images 生成与编辑，以及 Responses 中的原生 `image_generation` 工具声明或显式工具选择，
禁用时 HTTP 返回 `403` 和 `image_generation_disabled`，WebSocket 每个 `response.create` 独立校验并返回对应错误事件。
普通图片输入和 Codex 被动声明的 `image_gen` namespace 不触发拒绝；实际 Images 调用仍受限制。
请求采用开始时冻结的权限，重试期间保持不变。attempt 中间件添加生图工具时，发送前会复核所选账号的分组权限

未绑定分组，或至少一个启用的绑定分组开启 `allowSubagents` 时，客户端可以按自身配置启动协作子代理。
已绑定分组且没有启用分组允许协作子代理时，Codex 模型目录呈现 `multi_agent_version: "disabled"`。
网关按协作子代理元数据识别独立请求，HTTP 或 WebSocket 的 `response.create` 在转发前返回 `403` 和 `subagents_disabled`。
主会话、审查和上下文压缩请求仍可使用

## 7. Client Key

| 方法 | 路由 | 主要 query/body | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/client-keys` | `cursor`、`limit`、`search`、`sortBy`、`sortDirection` | 游标分页查询 |
| `GET` | `/api/admin/client-keys/options` | `groupId`、`cursor`、`limit` | 分页查询密钥选择项，可按绑定的账号分组筛选 |
| `POST` | `/api/admin/client-keys/create` | 创建字段 | 创建带账号范围的 Client Key |
| `GET` | `/api/admin/client-keys/reveal` | `id` | 显式读取完整明文 Key |
| `POST` | `/api/admin/client-keys/update` | 更新字段 | 原子更新名称、分组范围和限额 |
| `POST` | `/api/admin/client-keys/batch-update` | `ids` 和至少一个更新字段 | 原子更新 1 至 1000 个不同密钥，返回 `{ updated, configRevision }` |
| `POST` | `/api/admin/client-keys/reset-budget` | `{ id, period }` | 管理员清零日／周已用金额；`period` 为 `daily`、`weekly` 或 `all` |
| `GET` | `/api/admin/client-keys/statistics` | `id`、`period`、`metric`、`asOf` | 返回额度概览、周期合计、模型数和所选指标的每日趋势 |
| `GET` | `/api/admin/client-keys/statistics/models` | `id`、`period`、`asOf` | 返回每个模型的周期汇总、活跃天数和单日最高请求数 |
| `GET` | `/api/admin/client-keys/budget-reference-accounts` | `id`、可选 `search`、`cursor` | 按密钥账号范围搜索名称或邮箱，每批最多 20 条，仅返回账号标识和展示字段；`nextCursor` 为空表示已到末尾 |
| `GET` | `/api/admin/client-keys/budget-alignment` | `id`、`accountId` | 预览当前可对齐的账号日／周窗口及密钥窗口版本 |
| `POST` | `/api/admin/client-keys/budget-alignment` | `id`、`accountId`、`windowKey`、`startsAt`、`endsAt`、`revision` | 按预览对齐本期并返回新版本 |
| `POST` | `/api/admin/client-keys/enable` | `{ id }` | 启用 |
| `POST` | `/api/admin/client-keys/disable` | `{ id }` | 禁用 |
| `POST` | `/api/admin/client-keys/delete` | `string[]`，1–1,000 个不同 ID | 按[逐项结果](#批量添加测试与删除)返回，成功项为 `{ configRevision }`。插件托管或存在未到期的[任务绑定](../backend/crates/gateway-plugin/sdk/docs/providers.md#任务账号绑定)时该项 `problem.status` 为 409，优先提示托管，不返回任务标识。遇到首个失败后停止，后续标记为 `skipped` |

### 密钥选择项

`GET /api/admin/client-keys/options` 返回 `{ items, nextCursor }`，每项仅含 `id`、`name`、`prefix` 和 `enabled`，包括已停用的密钥。指定 `groupId` 时只返回显式绑定该分组的密钥，未限制账号范围的密钥不计入

按创建时间和 ID 降序排列，`limit` 与 `cursor` 沿用列表查询约束。翻页时保持分组条件，切换分组时省略游标

### 列表查询

`GET /api/admin/client-keys` 接受以下可选参数：

| 参数 | 默认值 | 约束 |
| --- | --- | --- |
| `limit` | `50` | 每页数量，整数 `1`–`65535` |
| `search` | 不筛选 | 去除首尾空白后最多 256 字节，不能包含控制字符；空字符串等同于未提供 |
| `sortBy` | `createdAt` | `name`、`enabled`、`createdAt` 或 `lastUsedAt` |
| `sortDirection` | `desc` | `asc` 或 `desc` |
| `cursor` | 从第一页开始 | 原样传入上次返回的 `nextCursor`；非空且最多 512 字节，不自行构造或解析 |

响应为 `{ items, nextCursor, total }`。`total` 为满足搜索条件的总数，`nextCursor: null` 表示已到末尾。
翻页时保持搜索和排序条件，`limit` 可调整；切换搜索或排序时省略 `cursor`，重新读取第一页。
游标绑定排序字段和方向；非法参数、未知查询字段、无效游标或排序不匹配按参数类型返回 HTTP 400 或 422

搜索仅匹配名称和标签，不匹配密钥值或可见前缀；不区分大小写，使用字面量包含匹配，`%`、`_` 和 `\` 按普通字符处理。
名称排序不区分大小写。按 `lastUsedAt` 排序时，未使用过的 Key 始终排在最后。排序值相同时按 Key ID 同方向排序

每项的 `lastUsedAt` 和[额度使用](#额度窗口与手动重置)反映密钥在所有平台的使用情况。`providerKinds` 只列出内置平台

### 统计与窗口对齐

周期合计、模型统计与趋势只计入该 Key 的[内置平台请求](#用量查询范围)。概览的 `budget` 单独返回当前[日周额度窗口](#额度窗口与手动重置)，与统计周期无关

按部署时区和请求开始时间统计近 7 天（`7d`，默认）或 30 天（`30d`）。概览返回截止时间 `asOf`（Unix 毫秒），切换指标与读取明细时可用其固定统计区间。趋势按 `metric`（`costUsd`、`tokens`、`requests`）返回周期排名前五的模型，其余合为一条曲线（`model: null`）。模型优先取上游实际模型，缺失时回退到请求模型，两者都缺失时为空字符串

模型和周期合计包含请求数、已知 Token、已知 USD 费用，以及费用是否含本地估算或存在缺失。只有免费输入计数时，费用为 `"0"`，`hasMissingCost` 为 `false`。无已知数值时对应金额或 Token 为 `null`，费用占比以该 Key 周期内的已知 USD 总额为分母

手动对齐时，从密钥可访问的内置账号中选择参考账号，使用该账号当前的整账号 24 小时或七天窗口。确认时复核预览边界和密钥窗口版本，按完成时间重算本期跨平台消费。窗口到期后密钥恢复原生日历规则。已失效的预览或不足以重算的费用历史返回冲突

### 创建与更新密钥

创建字段为 `name`、可选 `label`、`groupIds`、`maxConcurrency`、`requestsPerMinute`、可选
`dailyLimitUsd`、`weeklyLimitUsd`、`customKey`、`providerRequestProfileOverrides`、`peerSharing` 和 `validity`。更新请求携带 `id`，不接受 `customKey`。
`groupIds` 必须显式提交：空数组派生 `routingScope: "all"`，非空数组派生
`routingScope: "groups"`。`all` 只覆盖内置平台。独立 Provider 账号须由管理员在插件页加入 Key 绑定的启用分组。列表项返回分组引用 `groups`，以及从当前有效内置账号池派生的 `providerKinds`。该字段仅供展示，不能据此判断插件授权

创建成功返回 `201`，正文为 `{ id, prefix, plaintextKey }`；reveal 返回 `{ id, plaintextKey }`。
这两个响应包含完整明文 Key，调用方须安全保存。单个 Key 的更新、启用和禁用返回 `{ id }`，完整配置通过列表查询读取。删除始终提交 ID 数组，即使只有一项也返回 `{ items }`，按输入顺序读取各项结果

`peerSharing` 为 `{ enabled, sharePool, shareQuota, sharePlans }`，各项均为布尔值且默认 `false`。
创建时省略保持关闭；更新时省略或 `null` 保留整个配置，提交对象时替换完整配置，对象内省略项为 `false`。
列表项返回完整对象。`sharePlans` 需要 `sharePool`，开启 `enabled` 必须绑定非空 `groupIds`。关闭共享不改变其他开关值。每个开关公开的数据及可导出的账号见 [CPR 内置共享规则](#cpr-内置共享规则)

### 批量更新

批量更新只提交要修改的字段，各密钥保留其余配置。任一密钥或分组不存在、任一密钥的最终配置无效时，整批回滚

- `enabled` 设置启用状态。`groupIds` 替换全部分组，显式传空数组授权全部当前及未来内置账号，并移除对独立 Provider 账号和模型的授权
- `dailyLimitUsd`、`weeklyLimitUsd`、`maxConcurrency`、`requestsPerMinute` 可独立修改，零表示不限。修改限额保留已用金额及重置时间
- `peerSharing` 可单独修改 `enabled`、`sharePool`、`shareQuota`、`sharePlans`。开启互联需要绑定分组，共享套餐构成需要开启账号池概览
- `providerRequestProfileOverrides` 按 Provider 更新，显式传入某个 Provider 为 `null` 时恢复其全局配置。`installationSeed` 单独接受 UUID；仅修改身份配置时保留各密钥原有种子，仅修改种子时保留各自的身份配置

### Key 客户端身份

`providerRequestProfileOverrides` 按 Provider ID 保存身份选择，列表返回同名对象。创建时各项为完整配置对象，
未提供的 Provider 跟随通用设置。更新时省略某项保留原值，设为 `null` 清除该项覆盖。单次提交和每个 Key 合并后的配置均最多 256 项，每项最多 64 KiB。
独立配置整体覆盖通用设置，不逐字段继承。单个或批量编辑 Key 时，可将某个平台设为 `{"mode":"passthrough"}`。全局设置变更不会影响此选择。目录与选择规则见 [Provider 客户端身份](#provider-客户端身份)

OpenAI Key 的 `installationSeed` 接受带连字符的 UUID，保存时规范化为小写；通用设置不接受此字段。
在 `providerRequestProfileOverrides.openai` 中，继承全局 UA 时使用
`{"inherit":{"installationSeed":"3b11bc82-c666-417d-b9ff-2a34fd040385"}}`；独立预设、自定义 UA 和透传都将它与画像字段并列

- 省略、空字符串或 `null`：使用选中账号的安装身份
- 填写种子：按种子、Key 记录 ID 和账号记录 ID 派生安装 UUID；重启、UA 变化或凭据更新不改变结果，换 Key、换账号或修改种子会改变身份
- 种子不发送给上游，也不改写账号凭据；更改或清除种子使生效身份变化时，WebSocket 精确续写须重发完整上下文

### 名称与密钥值

创建和更新时去除名称首尾空白，并按忽略大小写、首尾空格的名称查重，重复返回 `409`。
更新排除当前记录，并发写入同样执行查重；失败不会留下审计或配置版本变更。
已有同名 Key 的凭据有效，编辑时须使用未被其他 Key 占用的名称

`customKey` 仅用于创建：省略、`null` 或空字符串时继续自动生成；非空时按原值保存，不追加前缀、
不截断、不修剪空白，也不要求固定长度。Key 须为 HTTP Bearer 可传输的非空可见 ASCII 字符，
支持标点，空格、控制字符和非 ASCII 文本会返回 `422`。重复 Key 返回 `409`，包括并发创建时。
应用不另设 Key 长度上限；创建请求和 `Authorization` 头仍受 Web 服务器及反向代理的通用大小限制。
更新接口不接受 `customKey`，防止修改策略时意外替换正在使用的凭据。
列表仅展示最多前 10 个字符，且至少隐藏一半字符；单字符 Key 的可见前缀为空。
完整密钥不进入普通 Debug 或审计

自定义 Key 创建示例：

```json
{
  "name": "迁入的客户端",
  "customKey": "example-platform-key/example+=",
  "groupIds": [],
  "maxConcurrency": 2,
  "requestsPerMinute": 0
}
```

创建、更新可传 `validity`，其中 `startsAt`、`expiresAt` 为带时区的 RFC3339 时间点。起点包含在有效期内，到达终点即失效。起止时间须成对填写，终点须晚于起点。
创建时默认立即生效且长期有效；更新时省略整个对象保留原有效期，传入对象会替换两个边界，两者同时为空可恢复长期有效。
列表提供 `validity`、查询时的 `validityStatus`（`scheduled`、`active`、`expired`）和按部署时区格式化的 `startsAtDisplay`、`expiresAtDisplay`。手动重置额度保留密钥有效期

自定义 Key 的分组权限、日／周限额和并发规则按本平台配置执行，不导入其他平台的历史用量

### 限额与调度

金额字段为非负十进制字符串，最多 10 位整数与 10 位小数，`"0"` 表示不限额。
创建时省略金额字段默认为零；更新时省略或 `null` 保留当前值，修改限额不会清空已用金额。
`maxConcurrency` 限制同一 Key 同时执行的请求数，`requestsPerMinute` 限制同一 Key 在最近 60 秒内成功准入的请求数。两项接受非负 64 位有符号整数，零表示不限

#### 额度窗口与手动重置

密钥列表的每一项、单 Key 统计的 `budget` 和自助概览的 `key` 都返回当前额度窗口。限额 `dailyLimitUsd`、`weeklyLimitUsd` 为十进制字符串，零表示不限额

- `dailyUsedUsd`、`weeklyUsedUsd` 为当前窗口已用金额，按[统一账本](#预算检查与结算)合计内置与插件平台的消费。有限额时页面用限额减去已用金额计算剩余，最低显示零
- `dailyResetsAt`、`weeklyResetsAt` 为 RFC3339 重置时间，`dailyResetsAtDisplay`、`weeklyResetsAtDisplay` 为部署时区的显示值。窗口尚未开启时相应时间为空


| 窗口 | 起止与续期 |
| --- | --- |
| 原生日 | 部署时区下一自然日界重置 |
| 原生周 | 首次准入当天日界起 7 个本地日历日，到期后下次使用再开 |
| [插件显式窗口](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#client-key-预算) | 按指定起止时间，不自动续期。未开始或已到期均拒绝准入，零上限也不例外。[数据面额度查询](#api-key-额度查询)在窗口过期后仍返回消费与结束时间 |
| 管理员重置 | 选定周期清零，退出显式模式，即刻开窗（日 24 小时、周 7 天）。返回 `{ id }`，通过 `/v1/usage` 可查新到期时间。本期结束后恢复原生日历规则 |

换时区不改已开窗口及金额，续开不重叠。手动重置保留限额、历史费用和审计，不改上游额度。费用按完成时间归属，重置前已完成的迟到费用排除，重置后完成的在途请求计入

同 Key 的 SSE 及每次 Responses WebSocket `response.create` 均计并发，空闲连接和内部重试不另占名额。策略更新在既有 Responses WS 下一请求生效，在途保留原快照。[独立 Provider 的 WebSocket 端点](#独立-provider-端点)按连接计并发

#### 并发排队与选号失败

运行设置可以分别启用 Key 与账号的有界排队。集群模式在各 Gateway 间共享 Key 和账号各自的并发、RPM 和等待名额。
Key 并发满时按 Key 等待；OpenAI 优先亲和下会话请求优先主账号，
繁忙时先按调度策略选择可用账号，临时分流不改写会话绑定；没有可立即使用的账号时才按配置排队。严格亲和下已有绑定的后代线程只等待当前会话账号，
根线程迁移后跟随新账号。绑定账号达到本地额度上限时，子线程等待额度恢复或根线程换号。因额度暂停或模型权限受限而等待超时时，
提示会说明相应原因，错误码为 `concurrency_queue_timeout`。
绑定缺失时，任何有可靠会话身份的请求都可按调度策略原子首绑，后续请求沿用该绑定

- **严格亲和**　后代线程始终排队，受 `accountQueueTimeoutSeconds` 和请求截止时间约束。每队上限取 `maxWaitingPerAccount`，设为 0 时按 1,000 人计
- **会话绑定**　来源可识别的 Search、Images、媒体文件创建与 Live 创建共用[会话绑定](architecture.md#6-路由账号范围与-continuation)。主账号无生图资格时后代可按 [Images 规则](#images-请求)借号
- **容量不足**　普通请求未开启账号排队且容量不足返回 `503` / `account_capacity_unavailable`。无候选返回 `no_available_provider`。排队仍校验账号范围、模型权限、RPM 与金额限额。[插件选号](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#路由调度与观察)仍须通过资格与租约检查

OpenAI 上游 `cyber_policy` 拒绝会在当前会话排除相应账号一小时。固定账号只看绑定范围，严格亲和后代仍按原规则等待

| 时机 | 结果 |
| --- | --- |
| 同次请求换号耗尽 | 保留上游原始错误，已开始交付时使用流内错误，不改 HTTP 状态 |
| 后续请求全部账号被排除且无上游错误可交付 | 本地返回 `400` / `cyber_policy`，禁止自动重放。停止重试该会话，不能据此判定账号封禁或服务不可用 |

xAI 由本地账号/模型冷却、无可选账号、并发容量不足及选号基础设施不可用引起的终态错误返回 `503`，
保留 `account_unavailable_error` 类型和各自的机器码；可用备用 Provider 仍按路由范围与换号预算尝试。
同次请求选号耗尽时保留最近一次上游失败，新的基础设施故障仍按自身原因报告

默认队列满返回 `429` / `concurrency_queue_full`，排队超时返回 `429` / `concurrency_queue_timeout`；
WebSocket 使用对应错误事件。等待期间不发送上游请求，取消后释放等待位置，排队重查不重复计入 RPM。
SSE 在 Key 准入完成并取得执行会话前不发送保活帧，此阶段保留 HTTP 错误状态；
Responses、Chat Completions 和 Messages 在取得会话后为账号等待发送心跳，已开始交付的失败沿用各入口的流内错误合同

#### 预算检查与结算

任一周期达到限额后拒绝新请求。单机还计入当前进程接管的待结算费用。集群按共享账本和已持久登记终态、尚未入账的费用合计，按请求 ID 去重。已准入请求可完成并使金额超过阈值。
HTTP 返回 `429`，`error.code` 为 `key_daily_budget_exceeded` 或 `key_weekly_budget_exceeded`，
并附 `Retry-After`；WebSocket 每次 `response.create` 执行相同检查并返回协议错误事件。
内置与插件平台共用账本，累计上游或插件上报以及按用量与价格计算的 USD 费用。无法取得费用的尝试按零累计，
保留错误和用量诊断。集群中执行进程失联且无法确定请求终态时，保留待核对记录。内部重试中已经取得的费用仍会累计。
预算检查超时、存储不可用或待结算队列无法接受新请求时返回 `503`、`key_budget_unavailable`

自动结算按网关请求 ID 幂等执行。单机异步写入，集群持久登记后按请求结算。额度查询以账本已提交的金额为准。
删除 Key 会撤销访问，保留请求记录和原 Key 的费用账本。删除前先释放仍有效的任务绑定，并解除资源归属。需要立即阻止新请求时，可先停用 Key，再等待绑定到期。
同名新 Key 单独记账。请求记录按 `usageRetentionDays` 清理，费用账本不受该设置影响

## 8. 运行设置

[设置字段](#设置更新字段) · [平台设置](#平台运行设置) · [隐私策略](#隐私策略) · [调度](#智能调度) · [模型定价](#模型定价) · [客户端身份](#provider-客户端身份) · [账号保护](#账号错误保护) · [会话保护](#会话错误保护)

| 方法 | 路由 | 说明 |
| --- | --- | --- |
| `GET` | `/api/admin/settings` | 读取运行设置 |
| `POST` | `/api/admin/settings/update` | 原子保存运行设置，平台设置与画像按内置平台更新，保留[独立平台的映射](#模型映射) |
| `POST` | `/api/admin/settings/location/detect` | 无请求体，检测网关服务器直连出口的位置，不保存设置 |
| `POST` | `/api/admin/settings/privacy/preview` | 使用管理员提供的样本预览隐私规则，不保存设置或样本 |
| `GET` | `/api/admin/settings/client-downloads/codex-desktop/windows` | 提取 Codex Desktop Windows 离线安装直链；`refresh=true` 强制刷新进程内短缓存 |
| `GET` | `/api/admin/settings/client-profiles/{provider}` | 读取指定 Provider 的可选配置和 `globalConfiguration` |
| `POST` | `/api/admin/settings/client-profiles/{provider}/preview` | `{ configuration }`，完整配置对象或 `null`（解析当前通用设置）；使用已加载版本与最近检查时间，不触发上游检查或保存 |
| `GET` | `/api/admin/settings/admin-api-key` | 只返回管理 API Key 是否存在 |
| `POST` | `/api/admin/settings/admin-api-key/delete` | 删除管理 API Key，成功返回 204 |
| `POST` | `/api/admin/settings/admin-api-key/regenerate` | 重新生成并一次性返回完整管理 API Key |

更新须带读取时的 `configRevision`，版本校验、替换与审计原子提交。设置已修改或版本超前时返回 `409`，重读并确认差异后再提交。独立调价或轮换管理密钥只推进发布版本，不使草稿失效。成功返回新版本，新请求使用发布快照

保存冲突或写入结果不确定时，保留原始设置与草稿，重新读取最新配置。回读已与目标一致时无需再次提交。仍有差异时，核对同一字段的冲突，保留其他人的独立变更，再以最新 `configRevision` 显式保存。回读失败时继续保留草稿

位置检测忽略进程代理，沿用代理探测的超时与并发限制。成功返回 `status: detected` 与 `location`，双栈时区不一致返回 `conflict`，出口或位置不可得返回 `failed` 与 `message`。保存后生效

### 设置更新字段

| 用途 | 字段 |
| --- | --- |
| 并发控制版本 | `configRevision` |
| [提示词改写](#提示词改写) | `promptRewriteRules` |
| [客户端身份](#provider-客户端身份) | `providerRequestProfiles` |
| [请求位置](#请求位置) | `requestLocationEnabled`、`requestLocation` |
| [平台运行设置](#平台运行设置) | `providerSettings`，按 Provider ID 提交 |
| [OpenAI 请求设置](#openai-请求设置) | `openaiRequestSettings` |
| [隐私策略](#隐私策略) | `codexPrivacyPolicy` |
| [模型映射](#模型映射) | `modelMappings` |
| 凭据刷新 | `refreshMarginSeconds`、`refreshConcurrency` |
| [并发与排队](#并发与排队) | `maxConcurrentPerAccount`、`maxRpmPerAccount`、`maxWaitingPerKey`、`maxWaitingPerAccount`、`openaiGuardianReservedConcurrency`、`keyQueueTimeoutSeconds`、`accountQueueTimeoutSeconds`、`switchAccountOnQueueFailure` |
| [同账号重试与等待](#容量拒绝与重试) | `maxSameAccountRetries`、`maxRetryAfterSeconds`、`overloadWaitAction`、`overloadRetryDelaysSeconds` |
| [亲和与换号](#账号亲和与换号) | `accountAffinity`、`sessionAffinityTtlHours`、`migrateSessionOnAccountLoss`、`maxAccountRotations` |
| [调度策略](#智能调度) | `rotationStrategy`、`smartScheduling`、`quotaResetWindowWeights` |
| [请求解压](#请求解压上限) | `responsesMaxDecompressedBodyBytes` |
| [客户端识别与版本检查](#codex-客户端版本检查) | `requireCodexClient`（必填）、`minCodexDesktopVersion`、`minCodexCliVersion` |
| [历史保留](#历史保留) | `usageRetentionDays`、`opsEventRetentionDays`、`auditRetentionDays` |
| [账号错误保护](#账号错误保护) | `accountErrorProtection` |
| [会话错误保护](#会话错误保护) | `sessionErrorProtection` |
| [账号预热](#账号预热) | `accountWarmupEnabled`、`accountWarmupCron`、`accountWarmupModel` |
| [主动额度重置卡](#主动额度重置卡) | `resetCreditOnLowWeeklyQuota`、`resetCreditAlsoOnExpiry`、`resetCreditLeadMinutes`、`resetCreditMaxWeeklyRemainingPercent` |

### 平台运行设置

原生设置接口只返回内置平台的 `providerSettings` 和请求画像，提交插件平台的配置或画像会被拒绝。`providerSettings` 按平台 ID 更新。省略的平台保留原值，提交的平台对象整体替换，空对象使用该平台默认值。例如

```json
{"providerSettings":{"antigravity":{"backgroundRefresh":false}}}
```

这是设置更新中的一个字段，完整请求仍须携带 `configRevision` 和其他必填项。Antigravity 的 `backgroundRefresh` 默认 `true`，控制 OAuth 账号的额度与模型目录查询：

| 条件 | OAuth 账号查询行为 |
| --- | --- |
| 首次授权或导入创建账号 | 无论开关状态，保存后均异步查询初始额度和目录 |
| `true`（定时刷新） | 后台按需刷新。周期额度查询跳过停用、凭据无效或已封禁的账号 |
| `false`（零主动探测） | 后台停止周期查询。重新授权、更新已有账号以及读取目录时不自动补查，需要新数据时手动刷新额度或目录 |

「定时刷新」会在有用量的窗口重置 2 分钟后安排复查。即使其他组仍可用、期间没有新请求，也会复查。整号耗尽时按账号恢复时间复查。账号页自动读取已保存的额度，实际用量以上游查询结果为准

额度上游查询失败按账号退避，连续失败等待 30、60、120、240、300 秒，上游要求更久时遵从其等待时间；手动刷新也遵守当前退避，其他账号继续查询。同账号、凭据版本及查询身份的并发刷新合并执行。每次额度刷新核验账号项目和套餐。Cloud Code 刷新时重查项目目录以取得逐模型额度。仅有 AICode 目录的账号已有相符额度快照时，复用一小时内、凭据版本与套餐相符的目录。此时额度和目录分别查询，目录查询失败仍保留已取得的额度

该开关控制[重置预热的自动额度复查](#额度桶与预热)，不影响显式启用的预热请求、OAuth 凭据续期、生成响应中的被动积分余额更新、GenAI API Key 账号的目录刷新或模型调度。OAuth 账号按上游额度分组调度，同组模型共享 5 小时、周等窗口。任一窗口耗尽即暂停该组，所有组都耗尽时账号显示「配额耗尽」，首个组恢复后账号可重新参与调度。上游未提供期限时等待 5 分钟

关闭后台查询后，仍可对已启用的账号执行连接测试。生成正常完成、未开启自动使用点数且响应没有返回点数余额时，测试会解除同组在请求发出前已有的额度拒绝。测试期间新增的拒绝、其他组的限制和已耗尽的额度窗口继续生效。此操作不额外查询上游额度

### 模型映射

`modelMappings` 按客户端模型名精确映射，例如 `{"team-model":"gpt-5.4"}`。名称须非空、最多 256 字节且不能包含 ASCII 控制字符。全局映射可串联，遇到循环或到达 20 次映射上限时使用原始模型名。未命中的模型原样参与选路

独立平台的限定名和直接或间接指向它的别名归插件管理。例如 `team-chat → p-team-b/chat` 和 `help → team-chat` 都不出现在原生设置中。原生接口保存时整体替换可见映射，自动保留这两项，提交以限定名或保留别名为源或目标的映射返回 `422`。保留项和原生配置合计最多 512 项

受信插件通过 [SDK 运行设置](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#公开服务)维护完整映射。停用或删除平台后，其限定名和仍指向它的别名不会转给内置平台。请求级设置也可调整映射，目标仍须符合账号、模型和功能权限

普通扩展目录中的别名直接使用其声明的 Provider 与目标，不再展开目标的别名或全局映射。别名不能占用独立平台的命名空间或劫持指向它的映射。目录和请求使用同一目标，仍受[账号模型限制](#账号模型限制)约束

### 历史保留

`usageRetentionDays` 控制请求明细及其用量统计的保留天数，默认 31，须为正整数，不设业务上限。
`opsEventRetentionDays` 与 `auditRetentionDays` 分别控制独立运维事件和管理审计，默认 30、90，均须为正整数

清理任务每轮读取已保存设置，按完成时间分批删除过期请求及关联事件，不删除运行中的请求；有界单轮结束后等待一分钟再检查。
缩短保留期后，已有过期数据逐批清理，清理结果不可恢复；Client Key 结算账本不受影响

独立 Provider 的任务账号绑定按插件指定的时间到期，由同一清理任务分批回收，不受以上三个保留天数影响

统计在后台异步更新，清理期间可短暂包含已删除请求的统计贡献，投影完成后更新为剩余数据。
查询范围无需随保留期缩短，超出保留期的已清理数据不再计入结果

### 账号预热

定时账号预热默认关闭。在「系统设置 → 平台设置」中分别配置 OpenAI 和 Antigravity。预热会发送真实的生成请求，可能消耗套餐额度，能否启动窗口由上游决定。

| 平台 | 定时开关、时间与模型 | 预热内容 |
| --- | --- | --- |
| OpenAI | `accountWarmupEnabled`、`accountWarmupCron`、`accountWarmupModel` | `providerSettings.openai.warmupPrompts` |
| Antigravity | `providerSettings.antigravity` 下的 `warmupEnabled`、`warmupCron`、`warmupModels` | `providerSettings.antigravity.warmupPrompts` |

`warmupPrompts` 为最多 16 条短句的数组，每条 1 至 256 个字符，不含控制字符或首尾空白。在界面中按回车添加一条，也可粘贴多行批量添加。界面会忽略空行并移除首尾空白。每次随机发送一条。省略或传空数组时使用内置日常短问题，例如「周五之后是星期几？」。关闭定时预热后仍可为[重置预热](#额度桶与预热)配置内容。

Antigravity 的 `warmupModels` 最多包含 16 个不同的上游模型 ID，每个最多 128 字节。开启时至少填一个。按账号已确认的额度组分开执行，每组按输入顺序选用首个可用模型。只处理可用 OAuth 账号，已活跃的 5 小时窗口跳过。后台额度查询关闭时仍可使用已有分组和重置时间，获取新数据需要手动刷新。

两个平台的 Cron 均为字符串，使用半角分号（`;`）分隔多条五段 Cron 表达式，总长度（含分隔符）不超过 255 字节，各条不可留空。默认空字符串，关闭时允许留空。
每条规则按部署时区依次匹配分、时、日、月、星期。任一规则命中即执行，例如 `"58 5 * * *;59 10 * * *"` 只在每天 05:58 和 10:59 触发。
支持列表、范围和步长，例如 `0 8,13,19 * * *` 每天执行三次，`0 8 * * MON-FRI` 在工作日 08:00 执行。
星期可用 `SUN` 至 `SAT` 或数字 1 至 7（日到六），同时指定日与星期时两者均须满足。
每个平台同一分钟只领取一次。OpenAI 的 `accountWarmupModel` 默认 `null`，开启前必须填写有效表达式并显式选择模型。

OpenAI 任务面向可用的 Codex OAuth 账号，跳过额度耗尽或达到调度上限的账号。账号级五小时窗口已用比例大于 0 且距离重置仍超过 30 分钟时，也跳过预热。
0% 或缺少活跃证据时允许一次轻量预热，不通过倒计时差值判断活跃，也不额外回查额度。
已开启重置预热的账号还会检查本轮成功预热记录，缺少短窗口时抑制 5 分钟内的重复发送。缺少证据且显示 0% 的账号仍可能收到预热请求。
不存在的本地时刻跳过，重复时刻只执行较早一次；执行进度跨重启保留，时钟回拨不补跑已领取时刻之前的时段。
预热每轮采用当前 OpenAI 全局客户端画像，不使用单个 Key 的覆盖；安装身份按[请求头与身份](#请求头与身份)使用账号持久化值。
只有收到响应成功终态才记为预热成功；预热不计入客户端业务用量

### 请求位置

`requestLocationEnabled` 是必填布尔值，默认 `false`。开启时应用已保存的全局 `requestLocation`，关闭后保留配置值。
`requestLocation` 是必填的完整对象 `{ country, region, city, timezone }`，不接受 `null`；初始保存值为
`{ country: "US", region: "Ohio", city: "Piketon", timezone: "America/New_York" }`。
字段约束与[代理位置](#独立代理管理--managed-proxies)一致。全局自定义开启后，OpenAI Responses 使用全局位置，
关联代理配置了自定义位置时优先使用代理值。保存后通过现有配置发布机制对新请求生效，
已开始请求及其重试保持同一份全局值；普通文本、绝对时间戳和数据驻留要求不受影响

Antigravity 不应用这组国家、区域、城市和时区覆盖，原生请求中的位置相关业务字段继续透传；网络出口仍使用所选账号的代理

### OpenAI 请求设置

`openaiRequestSettings` 统一保存请求国家、关联标识隔离范围、OAuth 审核模型、数据驻留和账号路由。更新设置时必须提交完整对象，仅修改其他设置时从当前设置读取并原样提交。默认值如下

```json
{
  "requestCountry": { "mode": "default" },
  "correlationScope": "client_account",
  "oauthGuardianReviewModel": true,
  "residency": null,
  "accountRoutingOverride": null
}
```

`oauthGuardianReviewModel` 控制 [OAuth 同步审核专用模型](#正文兼容)，必须为布尔值

`openaiRequestSettings.requestCountry` 仅控制发往 Codex OAuth 上游的 Responses 请求顶层字段 `request_country`。API Key 上游保留客户端原值，包括显式 `null`，客户端省略时也省略。保存后对新请求生效

| 管理端选项 | 设置值 | 发往上游的字段 |
| --- | --- | --- |
| 跟随位置 | `{"mode":"follow_location"}` | 先取代理位置，再取已开启的全局位置。两者都没有时发送 `null` |
| 空值 | `{"mode":"default"}` | 默认选项。始终发送 `"request_country": null`，包括客户端传入国家、代理或全局位置已配置的情况 |
| 透传 | `{"mode":"passthrough"}` | 保留客户端原值，包括显式 `null`；客户端省略时也省略 |
| 自定义 | `{"mode":"custom","country":"CA"}` | 始终发送指定的两位大写 ASCII 国家码，独立于城市、时区和全局位置开关 |

#### 关联标识隔离范围

`openaiRequestSettings.correlationScope` 必填，控制发往 OpenAI 的[会话、线程、窗口标识与缓存键](#会话标识与请求隔离)。两种策略都按 Client Key 记录 ID 和原始标识隔离。

| 取值 | 同一 Client Key 下的换号行为 |
| --- | --- |
| `client_account`（按账号隔离，默认） | 映射还包含所选账号记录 ID。换号时使用新账号的标识和缓存键，切回原账号恢复原值 |
| `client_key`（跨账号沿用） | 换号后沿用相同的标识和缓存键。上游可以据此关联不同账号的请求，不保证缓存命中 |

保存后对新请求生效，已有会话后续请求的标识也会随策略改变。执行中的请求及其重试沿用原策略。该设置不改变本地选号、账号安装身份、文件归属或原生续接规则。

#### 数据驻留与路由

`openaiRequestSettings` 中的 `residency` 和 `accountRoutingOverride` 独立于客户端身份与请求位置，均为可选字符串，默认 `null`，分别设置 `x-openai-internal-codex-residency` 和
`x-openai-account-routing-override`。值必须能作为 HTTP／WebSocket 请求头发送（ASCII 文本），原样保留，不限制为固定选项。
参考值分别为 `us` 和 `us`、`us_cr`。字段省略或为 `null` 时删除对应请求头，空字符串发送空头值；管理端留空保存为 `null`

保存后对新请求及后续后台操作生效，无需重启。正在执行的请求及其重试保留原值，WebSocket 连接按最终握手头隔离。

### OpenAI WebSocket 连接池

`openaiWebsocketPool` 为必填完整对象，连接池始终启用。五项配置如下：

| 字段 | 默认值 | 约束与用途 |
| --- | --- | --- |
| `maxAgeMs` | `3300000` | 大于零，单条连接的最大寿命，单位毫秒 |
| `maxConnecting` | `8` | 1–4294967295，所有账号共用的并发建连上限 |
| `fastPathBudgetMs` | `800` | 1–15000，允许回退 HTTP 的请求在 WS 建连期间连续无进展的最长等待时间，也用于限制同一会话并发分支等待空闲连接或代理名额的时间，单位毫秒 |
| `idleTimeoutMs` | `300000` | 大于零，未绑定活跃下游 WS 的连接归池后的空闲回收时间，单位毫秒 |
| `streamIdleTimeoutMs` | `300000` | 非负整数，等待上游业务消息的毫秒数，0 使用默认 300000 毫秒 |

同一会话的 HTTP 并发分支等待空闲连接和申请代理名额共用一个期限，开始建连后单独计时。
使用共享代理限额时，网关在等待期间定期检查其他节点是否已释放名额。重试、其他分支取消或连接归还都不会延长等待期限。
从开始建连计时，TCP 连通或收到代理、TLS、WS 握手数据时重新计时。共享同一次建连的请求沿用已有进度。
连续无进展达到设定时长时，允许回退且尚未发送业务请求的调用改用 HTTP/SSE，池化连接可在后台继续建立。
握手总时长仍受 15 秒建连超时和剩余连接预算限制。

保存后无需重启，新请求及 WS 下一轮读取新配置，正在执行的请求及其重试保留原快照。
新请求的建连准入使用新上限，在途建连继续计数且不会被取消。最大寿命与空闲回收期限随新连接固定，旧连接沿用创建时的期限；保存设置不重建连接池或断开存量连接。

### 隐私策略

`codexPrivacyPolicy` 为必填对象，默认 `{ enabled: false, onError: "skip_rule", rules: [] }`。
策略作用于 OpenAI Provider 发往上游的 Responses、Messages 和独立 JSON 端点请求，不控制客户端直接发送的遥测。
规则按列表顺序执行，关闭策略或单条规则会保留配置。没有字段保护名单，认证、会话、工具等字段也可配置；改写后对上游行为的影响由配置者承担

每条规则包含唯一 `id`、`name`、`enabled` 和非空 `steps` 数组。步骤按顺序执行，后续步骤读取前序步骤的结果，
共享规则开关和执行结果。每个步骤包含 `scope`、`selector`、`action`、`pattern`、`replacement`、
`value`、`replaceAll`、`caseInsensitive`、`multiLine`。请求与返回均使用 `steps` 结构

#### 规则范围与匹配

作用范围如下：

| `scope` | 选择对象 |
| --- | --- |
| `turn_metadata` | 请求头、正文及 `client_metadata` 中的 turn metadata 对象，各副本独立处理 |
| `desktop_git_context` | 自动附加的 Desktop Git 上下文中解码后的 JSON 对象 |
| `environment_text` | 已识别的环境上下文或 Desktop 时间上下文文本，`selector` 为 `$` |
| `request_body` | 最终出站 JSON 正文 |
| `request_header` | 最终业务请求头，`selector` 直接填写头名称，重复头逐个处理 |

JSON 路径支持 `$`、`.成员`、`["带特殊字符的键"]`、`[索引]`、`.*` 和 `[*]`，不支持递归和过滤表达式。
缺少字段视为未命中；类型不符属于执行失败。`regex_replace` 替换字符串，`set_value` 保持原字段类型设置 JSON 值，
`rename_key` 替换所选对象的直接键名，重名时失败；`remove_field` 删除所选字段或数组项，不能删除作用范围根节点。
`anonymize_project` 仅用于 `turn_metadata` 的 `$.workspaces`，`pattern` 必须为 `null`，按账号与逻辑会话改写项目名，保留父目录、用户名及映射内的 metadata
删除动作的 `pattern: null` 表示无条件删除，字符串模式表示只删除字符串值匹配的字段或数组项。
请求头规则生成的值必须是 ASCII 文本，以保持 HTTP 与 WebSocket opening 的一致性；metadata 范围会自动转义 Unicode

WebSocket 请求头在握手时发送。隐私规则改变握手头时，普通请求按对应连接身份选择连接，
处理结果稳定时可继续复用，不因每次执行删除动作而重连。
依赖原连接的精确续接在响应排除项等连接归属条件仍匹配时保留原连接，规则变更不能撤回已有握手发送的值

Responses [明确换号](#请求头与身份)时自动清理 `ws_request_header_oai_client_session`，无需启用隐私策略。
如需每次请求都删除该字段，在 `request_body` 范围用 `$.client_metadata.ws_request_header_oai_client_session` 配合 `remove_field`。
若自定义 turn metadata 中也包含同名字段，需在 `turn_metadata` 范围单独匹配 `$.ws_request_header_oai_client_session`

`turn_metadata` 范围的 `$.workspaces` 配合 `remove_field` 删除整个工作区映射，工作区类型 `$.workspace_kind` 需单独匹配；
`$.workspaces.*.associated_remote_urls.*` 配合 `remove_field` 和 `pattern: "private-org"` 只删除命中的远端；
`$.workspaces` 配合 `rename_key` 可改写工作区路径键名。环境文本替换必须保留 XML 包裹结构

#### 工作区预设

管理端提供「统一工作区信息」预设，生成一条含多个步骤的规则，仅处理 turn metadata 的 `workspaces`：

- `/home/<用户名>`、`/Users/<用户名>` 及 Windows 用户目录中的用户名改为 `user`，保留其余目录结构和项目名
- Git 远端 URL 的账号或组织路径段改为 `alex`，保留协议、主机和仓库名，支持 HTTP(S)、SSH、Git 协议和 `git@host:owner/repo` 形式；多级命名空间及本地远端路径保持原值

提交、分支、工作区标识和会话关联信息保持原值。正文中的工作目录及其他执行路径也保持原值，
供客户端工具使用，仍可能包含真实用户名和项目名。安装身份由账号隔离逻辑处理，
UA、平台参数及自动 Git 上下文版本由 [OpenAI 上游客户端身份](#openai-上游客户端身份)管理。
保存后的规则按其 `steps` 执行，不随预设定义变化

「按账号与会话匿名化工作区」预设生成一条含六个步骤的规则，前两步处理路径，后四步与「清理 Git 元数据」相同

1. `anonymize_project` 根据原始路径生成项目化名，保留分隔符与父目录
2. `rename_key` 将 Linux、macOS 和 Windows 用户目录中的用户名改为 `user`，替换内容可自定义
3. `remove_field` 删除 `$.workspaces.*.associated_remote_urls`
4. `remove_field` 删除 `$.workspaces.*.latest_git_commit_hash`
5. `remove_field` 删除 `$.workspaces.*.has_changes`
6. `remove_field` 在 `desktop_git_context` 范围用 `$.*` 清空自动 Git 快照

各步骤可以修改、删除或调整顺序；用户名替换与 Git 信息处理不由项目匿名化动作隐式执行。
工程名取原名的前 48 个字母或数字打乱顺序，再加两组 1～1000 的数字和短后缀；没有字母或数字时使用 `project`。
例如 `codex-proxy-rs` 可变为 `xrpceodxroys-427-83-a1b2c3d4`。同一 Client Key、账号、逻辑会话和工作区的化名在重试与重启后保持一致；
换账号、新会话或更换工作区重新派生化名，切回原账号和原会话恢复对应化名，不保存路径映射表。正常令牌续期与代理出口变化不重置化名。
真实执行目录、普通对话和工具参数保持原值，仍可能暴露真实路径

工作区必须是绝对路径，映射值必须是对象。缺少稳定会话身份、路径无效或化名冲突时按策略失败模式处理，不随机补造会话。
预览从样本请求头或正文识别会话，可在样本的 `headers` 中填写 `"session-id": ["example-session"]`；预览只使用样本身份，实际出站另外按 Client Key 和选定账号隔离

单独使用「清理 Git 元数据」只执行第 3～6 步，保留工作区路径。两种预设均保留工作区的其他字段，没有其他字段时路径对应的值为 `{}`

清空自动 Git 快照会删除分支、上游、工作树标识及快照内的版本和会话信息等全部字段。
快照识别覆盖旧版 `<external_codex_git_state>` 包裹和新版 `agent` 命名空间下名为 `codex_git_state`、不带 `call_id` 的独立 `function_call_output`。
保留消息顺序和 XML 结构，`<git>` 内的 JSON 变为 `{}`。普通对话和带 `call_id` 的工具结果保持原值

#### 执行限制与失败处理

一条规则内的所有步骤和承载副本共同提交或回滚。例如，使用「按账号与会话匿名化工作区」时，若自动 Git 快照解析失败，
「跳过当前规则」也会撤销本条规则的路径匿名化。目标为 `null` 时仍遵循类型校验与失败策略，路径键重名时失败，不合并不同工作区

正则使用 Rust `regex` 语法，不支持前后顾或模式反向引用；替换内容支持 `${1}`、`${name}` 和字面量 `$$`。
`replaceAll` 控制首个或全部匹配，另支持忽略大小写和多行锚点。最多 32 条规则，所有规则合计最多 32 个处理步骤；路径最多 16 层、1024 字节，
模式与替换内容分别最多 4096 字节，固定值编码后最多 4096 字节。XML 上下文最多 10000 个节点，环境文本最多 64 层。
隐私规则不限制请求正文总大小或改写新增内容的总大小。单个目标文本、正则替换结果及编码后的上下文各限 1 MiB，累计处理的输入文本限 16 MiB。
字段选择、目标处理与匹配等操作合计最多 10000 步。定位自动上下文时，跳过普通历史消息和图片不消耗步数。
执行检查点响应请求取消，步数超限报告「规则执行步数超限」，不以固定墙钟时长判定规则失败

执行失败时，`skip_rule` 撤销本条规则所有步骤在所有副本上的修改并继续，意味着本条脱敏未完成；
`reject_request` 阻止发送并返回 `400` / `privacy_policy_rejected`，提示隐私规则处理失败，
不因该错误自动重试或换号。设置保存时校验所有规则，包含未启用的规则

预览请求为 `{ policy, body, headers, turnMetadata }`，其中 `headers` 为头名称到字符串数组的映射，
`turnMetadata` 为编码后的 JSON 字符串或 `null`。正文最多 256 KiB，请求头与独立 metadata 合计最多 256 KiB。
响应返回处理后的三个承载值，以及 `outcomes: [{ ruleId, matches, status, reason }]`；
状态为 `disabled`、`unmatched`、`applied` 或 `skipped`，错误不回显请求内容或表达式

### 并发与排队

`maxConcurrentPerAccount` 是默认账号并发上限，初始值为 3，取值 0～4294967295；`0` 表示不限制。
账号单独设置的正数 `concurrencyLimit` 优先。留空时，互联账号使用有效快照中密钥的正数并发上限，最大取 4294967295。
无有效的上游正数上限时使用本机全局默认值。
无限并发仍统计在途请求，并遵守账号可用性与 Client Key 限制

`maxRpmPerAccount` 是每个账号在滚动 60 秒内的默认请求上限，更新运行设置时必填，初始值为 0。
账号的 `rpmLimit` 为 `null` 时继承默认值。两者均取 0～4294967295，`0` 表示不限，可对单个账号取消默认限制。
同一账号的所有 Client Key、模型、节点和 Guardian 审批请求共享计数。互联账号的上游 RPM 供展示，由上游独立执行

启用账号 RPM 后，每次成功取得账号调度租约计一次。排队复查和续租不计次，提前释放租约不退还次数。
重试重新取得租约时计入所选账号。达到上限时，调度器按亲和与换号规则尝试其他可用账号，无可用名额时按账号排队设置等待或返回容量错误

[调度插件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#账号调度)可在同一轮排除部分账号、暂缓另一些账号。排除全部候选或必须跟随的账号时，宿主按策略拒绝请求。OpenAI 格式的 HTTP 错误为 403 `policy_denied`，选号诊断分类为 `account_policy_filtered`。允许分流时先尝试其他可用账号，延迟等待沿用账号队列，不占账号并发、不计账号 RPM。重复延迟不重置等待时限

`maxWaitingPerKey` 与 `maxWaitingPerAccount` 是全局统一的普通排队容量，取值 0～1,000，默认 10，`0` 表示关闭；
每个 Key、每个账号各自独立计数，没有单对象覆盖字段。执行并发为 5、最大排队数为 5 时，
该对象最多容纳 5 个执行请求与 5 个等待请求。Key 并发为 0（不限）时跳过 Key 排队。
OpenAI 严格亲和下后代线程的会话账号等待不随普通账号排队关闭，见 [Client Key 等待规则](#7-client-key)。

| 字段 | 默认值 | 行为 |
| --- | --- | --- |
| `keyQueueTimeoutSeconds` | `30` | Key 排队超时，1～120 秒 |
| `accountQueueTimeoutSeconds` | `30` | 账号排队超时，1～120 秒 |
| `switchAccountOnQueueFailure` | `false` | 开启后，普通请求在账号队满或超时可再选一次允许且可立即准入的账号，不重新排队；关闭或无空位时返回原错误 |

两层从各自首次入队开始计时，账号重选、Provider 切换或内部重试不重置账号时限。
请求总期限优先，排队超时不中断已开始的上游生成。密钥排队失败、必须跟随根线程的后代与显式固定账号不触发换号。
OpenAI 已知会话的原生续写只在原账号排队。若等待超时且尚未发送，两种亲和模式均可在换号预算内尝试一次立即准入。
有空位时返回 `previous_response_not_found`，由客户端携带完整历史重发；没有空位时返回原排队超时。此恢复独立于普通排队换号开关。
OpenAI 严格模式成功换号后迁移绑定，优先模式临时分流时保留主绑定。
设置更新须提交两层队列容量、两个超时值和换号开关，对新请求生效

`openaiGuardianReservedConcurrency`（默认 5，取值 0～4,294,967,295）设置 Codex Guardian 自动审批的每账号独立并发，保存后对新请求生效。
Guardian 以 `subagent_kind` 或 `client_metadata.x-openai-subagent` 值 `guardian` 识别。取值 R 大于 0 时，
普通请求保留账号原上限 L，Guardian 单独计数并最多运行 R 个，两类请求互不占用名额，也不借用对方空位。
例如 L 为 10、R 为 3 时，可以同时运行 10 个普通请求和 3 个审批请求；普通并发不限时，审批仍受 R 限制。
设为 0 时关闭独立额度，Guardian 使用普通并发。开启账号排队后，审批请求单独按 FIFO 等待，
不受普通队列位置或单账号排队上限约束，仍受自身队列总等待容量与等待时限约束。
两类请求仍遵守账号可用性和 Client Key 限额。设置更新请求须包含该字段

### 账号亲和与换号

`accountAffinity` 是通用账号亲和设置，作用于 OpenAI、xAI 和 Antigravity，默认 `strict`（严格）
各 Provider 负责识别会话、投影账号资格和遵守原生续接约束，模式与 `sessionAffinityTtlHours` 随请求冻结

- `preferred` 优先主账号，容量不足可临时分流并保留仍可用的主绑定
- `strict` 优先同一账号，启用账号排队时等待繁忙的绑定账号，关闭排队或绑定账号不可用时，按迁移和换号设置决定是否重新绑定

Antigravity [原生生成](#antigravity-客户端原生生成)可从会话头或正文取得会话标识。Chat 只使用 `X-Http-Session-Id` 或其次的 `X-Session-Id`，发给 Google 的 `sessionId` 从该绑定键派生。两种生成入口按 Client Key、模型及入站协议隔离；无有效会话标识或执行计数时不建立绑定。允许迁移时按调度策略重选，凭据、额度、模型目录和权限仍由 Antigravity 检查

xAI 按 Client Key 和模型隔离绑定，依次使用 `prompt_cache_key`、`x-grok-session-id`、`x-grok-conv-id` 识别显式会话。只匹配到对话开头时，原账号失效后可以重选
选号使用共享的版本绑定、TTL 和模式。上游 session ID 与原生响应续接由 xAI Provider 管理，完整历史由客户端提交

OpenAI 在上述模式下还保留以下协议规则，包括带明确 Claude Code 会话身份的 [Messages 请求](#messages-请求)：

- `preferred`（优先）优先使用会话主账号，短时满载、限流或模型不匹配时临时分流，后备按同一会话的稳定顺序参与既有调度
  主账号失效且允许迁移时，在后备账号成功准入时原子迁移绑定
  分组调整后，当前 Key 仍可通过其他启用分组访问主账号时保留绑定。若失去访问权限，开启迁移的会话在后备账号成功准入时改绑，关闭迁移的会话仅临时分流
  额度耗尽且重置时间未知或距离当前时刻超过账号排队时限时迁移，接近重置时保留主绑定，并给刚过重置时间的额度复核同长度宽限
  原生续接仍固定其状态归属账号
- `strict`（严格）：同一会话共用账号，后代请求等待当前账号并跟随根请求换号；[原生 Images](#images-请求) 可按生图资格临时借号

插件显式选号及原生续写的状态归属约束在两种模式下仍然生效。
[视频文件](#视频直传与读取)、[Sound 任务和状态文件](#sound-声音生成)和 [Live 通话](#codex-live-语音通话)创建后固定在原 OAuth 账号，即使会话后来换号，已有资源也不会迁移。Redis 读取失败时拒绝请求，避免将资源交给其他账号。

Chat Completions 和 Responses 通过原生 OpenAI Provider 选号时，优先使用已有的 Codex 会话身份。Chat Completions 支持 `x-codex-turn-metadata` 中的会话与线程身份，以及 `session-id` 或 `session_id` 请求头。严格模式下，根请求可在绑定账号受模型限制时迁移，后代线程跟随根请求的账号

普通生成请求缺少有效 Codex 会话身份时，`preferred` 和 `strict` 模式按顺序使用第一个有效的选号提示

1. Chat Completions 和 Responses 先读取 `X-Session-ID`，再读取 `X-Conversation-ID`，跳过空值和纯空白值。同一 Client Key 下，两个接口按相同的头名和值共享绑定。头名不同则分别绑定
2. 仅 Responses 继续匹配客户端显式提供的 `prompt_cache_key`，缺少缓存键时按上游模型、开头的指令和首条用户消息的文本匹配。后续消息和工具列表不参与匹配

这些提示沿用当前模式的等待和分流规则。两个扩展头标识的会话仍受禁止迁移设置约束。网关按业务头透传它们，不用它们生成 `session-id`、`prompt_cache_key` 或原生续接身份

只有 `prompt_cache_key` 或相同开场内容时，OpenAI 将匹配的账号作为缓存偏好。即使禁止会话迁移，原账号失效后也可以重选。请求进入选号器前已指定账号时，网关仍检查指定账号的资格，跳过这类缓存偏好的读写

缓存偏好读写超时时，`preferred` 可以继续执行，`strict` 在发送前拒绝请求。没有可用提示时按普通调度选号

`sessionAffinityTtlHours` 是账号绑定及其会话关联的滑动保留时长，单位小时，默认 24，取值 1～720。
各类请求统一在发送前成功准入时按请求冻结值续期。
响应完成不回写或续期。调整时长不扫描已有 Redis 键，已有记录保留原到期时间，下一次成功准入时使用新值；
真正过期或丢失后按缺失绑定处理，存储读取错误不会被当作过期

`migrateSessionOnAccountLoss` 控制原账号失效时能否迁移仍有绑定的会话，默认 `true`（自动迁移），两种亲和模式均适用。原账号被禁用、删除、封禁或凭据过期、失效且无法自动恢复时生效。临时限流、并发已满、额度耗尽、下班或模型不匹配仍按既有调度规则处理

设为 `false`（禁止迁移）时，网关在选号时拒绝受影响的旧会话，不换号、不改写或续期绑定。首次选号被拒绝时返回 HTTP 400（`session_migration_blocked`），客户端可新建会话。原账号恢复后，保留期内的会话可继续请求。没有绑定或绑定已过期的请求按当前亲和模式正常选号

`maxAccountRotations` 限制单个请求因故障实际换号的次数，默认 3，取值 0～31。设为 0 时，普通限流、容量不足和建连故障都不会触发换号。
账号、单个模型或模型组额度耗尽，或上游明确指出该账号不支持目标模型时，即使剩余换号次数为 0 也可重选，且不扣次数。
普通权限错误和仅有 HTTP 429 状态不属于这些情形。API 支出上限和 Client Key 预算超限仍终止请求

首次选号、同账号重试和过滤不可用候选不计换号次数。单个请求最多尝试路由 32 次，包括同账号瞬态重试和额度耗尽后的重选。
重选仍受授权范围、固定账号、原生续接归属和安全重放条件限制。没有替代账号时保留最后一次上游错误

设置更新请求须包含账号亲和、亲和时长、原账号失效时的迁移设置、最大换号次数与[同账号重试次数、等待上限及过载处理设置](#容量拒绝与重试)。保存后对新请求生效，执行中请求及其重试沿用冻结值

### 请求解压上限

`responsesMaxDecompressedBodyBytes` 默认 67108864 字节（64 MiB），须为平台 `isize` 可表示的正整数。管理端按整数 MiB 编辑

| 对象 | 计量 |
| --- | --- |
| [生成与 Messages 输入计数](#请求解压) | 解压输出总量 |
| [语音听写](#语音听写) | 完整表单 |
| [独立 Provider 的 HTTP 端点](#独立-provider-端点) | 原始上传总量，按正文分派时还限制解压输出总量 |
| 插件受管 HTTP | 实际出站正文，含账号请求及压缩正文 |
| 插件[受管上游 WebSocket](../backend/crates/gateway-plugin/sdk/docs/upstream-adapters.md#websocket-连接) | 单条发送消息，复用时逐轮取预算 |
| [插件模型调用](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#key模型与模型调用) | 派生内部请求编码预算 |

发布后新请求生效。在途请求、路由、调度、attempt 及重试沿用原预算。显式 Key 随父调用绑定，结束后重绑取新值。无模型上下文的受管 HTTP 读当前值，无需重启

调低可能导致上传或转发返回 413。流式上传途中超限时，接收方可能已收到部分正文。调高会增加大请求内存。模型 Token、接收消息及响应缓冲上限独立

### 智能调度

`rotationStrategy` 可取 `smart`、`quota_reset_priority`、`round_robin`、`sticky`

`smartScheduling` 是必填的完整对象，仅在内置 `smart` 策略下生效，切换其他策略时仍保存其值：

```json
{
  "loadWeight": 1.0,
  "quotaWeight": 0.8,
  "healthWeight": 1.0,
  "latencyWeight": 0.5,
  "resetWeight": 0.0,
  "queueWeight": 0.0,
  "resetWindowWeights": { "fiveHour": 0.0, "weekly": 0.0, "monthly": 0.0 }
}
```

六项系数分别调整负载、剩余额度、健康、首个有效输出延迟、额度重置和排队压力的评分偏好，范围 `0～10`、最多一位小数，
至少一项大于 `0`。`0` 仅关闭对应评分维度，不放宽账号资格、额度或并发限制；系数不表示流量百分比。
缺少必填系数、系数为 `null`、未知字段及无效数值均返回 `422`，不写入配置。读取设置额外返回只读
`smartSchedulingDefaults`，内容为上述默认对象，用于恢复默认与自定义状态比较，不可提交到更新接口

`loadWeight` 将当前并发与同模型近期请求量计入总分。负载分为 `1 - 当前并发占用比例 - R / (10 + R)`，其中 `R` 为同模型最近 60 秒请求数。
两类压力独立扣分，负载分可为负数；每分钟 10 次请求对应 `0.5` 的近期压力，不是 RPM 限额。系数为 `0` 时并发负载和近期请求量均不参与评分，并发上限检查仍生效。
窗口按秒滚动，选号读取内存，后台异步保存短期快照，重启恢复仍在窗口内的计数；快照缺失或恢复失败时重新积累。可用会话绑定优先于评分

`resetWeight` 控制重置分在总评分中的比重。`resetWindowWeights` 的 `fiveHour`、`weekly`、`monthly` 分别是 5 小时、周和月的相对系数，取值为 0～10，最多一位小数。省略整个字段时三项均为 0。
全部为 0 时不计重置分。设为 `{"fiveHour":0,"weekly":1,"monthly":0}` 可只按周重置评分。只计算账号通用窗口，未知、缺失或已过期的周期贡献为零

`queueWeight` 只在没有可立即使用的账号、需要选择等待队列时参与评分，越大越偏向等待人数少的账号。
设为 `0` 时沿用最短队列规则；启用后结合其余五项评分选择队列。单机读取本进程队长，集群读取共享队长。只有开启账号排队才会生效，
不影响已入队请求的位置、队内 FIFO、容量上限或等待超时。两项默认均为 `0`

#### 按额度重置时间调度

额度调度 `quota_reset_priority` 使用独立的必填完整对象 `quotaResetWindowWeights`，与智能调度分别保存：

```json
{ "fiveHour": 0.0, "weekly": 0.0, "monthly": 0.0, "toleranceMinutes": 0 }
```

三个窗口系数必填，范围为 `0～10`，最多一位小数。全部为 `0` 时按最早有效重置时间排序；只启用一个窗口时仅比较该周期，缺失或已过期的窗口不回退到其他周期。
同时启用多个窗口时按加权重置分排序，保留时间容差设置但不分组。同分时依次比较并发占用比例、上次使用时间和账号 ID

`toleranceMinutes` 必填，取值为 `0～1440` 的整数。设为 `0` 时严格按上述顺序选号，正值启用组内分流：

- 从最早有效重置时刻起算，选入不晚于容差上限的账号。缺少有效时间的账号不入组；全部缺失时沿用同分规则
- 组内优先选择 `负载分 + 0.8 × 剩余额度比例` 最大的账号。负载分按上面的并发和近期请求量计算，不读取智能调度系数。剩余比例取本次重置窗口的值，计划用卡取周额度；未分类窗口用账号整体剩余比例，未知按 50% 计。得分相同时先选重置更早的账号，再用同分规则
- 例如 `{"fiveHour":0,"weekly":1,"monthly":0,"toleranceMinutes":30}` 下，周重置时间为 10:00、10:17、10:40 的三个可用账号，只有前两个参与分流。10:17 不会把容差上限推迟到 10:47

OpenAI OAuth 账号开启自动用卡并选择「混合触发」，或选择「临期」且剩余周额度上限留空时，已知的未来临期计划可把周窗口的排序时间提前。
额度调度比较周窗口时，取自然重置和计划用卡中较早的时间；全零配置也会将该时间纳入最早窗口比较。
到达计划时间或确认用卡后，该计划退出排序。用卡由[后台任务](#主动额度重置卡)独立执行。
读取设置额外返回只读 `quotaResetWindowWeightsDefaults`，三个窗口系数和容差均为 `0`，更新时不可提交该只读字段

两种策略均在没有可用亲和时，于最高可用权重层内选择账号，继续遵守账号资格、额度和并发限制。
原生续写账号绑定仍是硬约束。
配置随运行设置原子保存和发布，新请求使用新值，已开始请求及其重试沿用原快照，无需重启

### 模型定价

定价接口仅管理员可用，独立于运行设置的整体替换。原生接口只读写内置平台的价目。独立平台由[插件声明价目](../backend/crates/gateway-plugin/sdk/docs/providers.md#计价)。改价影响本地费用估算和 Client Key 的预算扣减，
不改变上游报告金额、订阅账号实际扣额或历史费用。请求开始时冻结价格，内部重试沿用同一份配置

| 方法 | 路由 | 请求与返回 |
| --- | --- | --- |
| `GET` | `/api/admin/settings/pricing` | 返回 `{ defaults, synced, overrides, supportedBands, syncedAt, syncedAtDisplay }` |
| `POST` | `/api/admin/settings/pricing/update` | `{ provider, models, change }`，成功返回 204 |
| `POST` | `/api/admin/settings/pricing/sync/preview` | 无 body；返回 `{ prices, skipped }`，不写入配置 |
| `POST` | `/api/admin/settings/pricing/sync` | `{ preview: { prices, skipped }, models: { openai: ["gpt-5.4"] } }`；成功返回 204 |

`supportedBands` 按 Provider 列出可设置的计费档位，修改价目时使用同一范围校验

#### 单价与计费档位

价目使用 `Provider → 精确上游模型 ID → { multiplierBps, bands }` 的映射。优先级为人工覆盖、已同步价目、
内置价目；按档位合并，不从客户端模型别名或响应模型猜测价格。`syncedAt` 为 ISO 时间或 `null`。
每个档位包含四个非负十进制字符串：`input`、`output`、`cacheRead`、`cacheWrite`，单位 USD / 百万
Token，范围 0～1000000、最多四位小数。`"0"` 表示免费，缺少整个档位表示继承；不能只缺少部分单价

`bands` 可用键为 `standard`、`fast`、`ultrafast`、`flex`、`long_standard`、`long_fast`、`long_ultrafast`、`long_flex`、`image`。
OpenAI 长上下文为输入超过 272000 Token，xAI 为输入达到 200000 Token；仍按 Provider 支持的
模型与服务档位判断是否能估算。[GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra)
内置标准和 Fast 的长短上下文价目，音频与视频帧按上游报告的输入用量计费，视频读取无额外调用费。
OpenAI 内置 Ultrafast 价目覆盖 `gpt-6-astra`、`gpt-6.1-sol`、
`gpt-6.2-astra` 和 `gpt-6.2-sol`，均按对应上下文标准价的 6 倍估算。
xAI 不接受 `flex`、`long_flex`、`ultrafast`、`long_ultrafast`、`image`。图像端点的 `standard`
用于文本输入，`image` 用于图像 Token；不能用文本输出单价替代图像输出单价。用量无法完整拆分时不估算

OpenAI 内置单独收取缓存写入费的型号中，`cacheWrite` 表示 30 分钟写入单价，12 小时写入按其两倍计费。
Responses 返回 `usage.input_tokens_details.cache_write_tokens_details` 时，按两种时长分别计算，
明细展示加权单价。时长明细不完整或与写入总量不符时不估算，仅返回总量时按默认 30 分钟计费

Antigravity 内置已登记 Gemini、Claude 和 GPT-OSS 模型的公开 API 参考价，思考档位共用对应基础模型单价；
参考价用于本地费用估算，不代表订阅套餐的现金账单。`models.dev` 同步通过 Provider 明确登记的对应关系读取
Google、Anthropic 和 Google Vertex 来源，未登记的内部型号不按名称猜测价格

Antigravity 支持 `standard`、`long_standard`、`image`。Gemini 2.5 Pro 在输入超过 200000 Token 时使用长上下文价；
图片输出按图片 Token 单价，思考输出仍按文本单价，混合输出明细展示加权单价。
输入已包含缓存，输出已包含思考 Token，不重复计费；含音视频或缺少必要模态计数、无法拆分异价缓存时费用未知。
JSON 或 SSE 完整结束后按最终累计用量保存一次费用快照

#### 倍率与批量更新

`multiplierBps` 为 0～1000000 的整数，10000 表示 1 倍、0 表示本地估算为零，最大 100 倍。
它作用于本地费用及对应明细，独立于服务档位；缺少计价依据的请求即使倍率为零仍然是费用未知

`provider` 使用 `GET` 的 `defaults` 返回的已注册 Provider ID，包括 `openai`、`xai` 和 `antigravity`；
没有内置价目的 Provider 返回空对象，仍可添加人工标准价。
`models` 为 1～500 个模型 ID，每个 ID 为
1～128 字节且不含空白、控制字符。`change` 为以下形式之一：

- `{ "action": "replace", "pricing": { "multiplierBps": 12500, "bands": { ... } } }`：替换选中模型的人工
  配置，未提供档位重新继承来源；内置和同步均未登记的模型必须包含 `standard`
- `{ "action": "multiplier", "multiplierBps": 20000 }`：设置目标倍率，保留已有人工单价；重复提交不连续相乘
- `{ "action": "reset" }`：移除人工单价与倍率，恢复同步价或内置价；仅有人工价格的模型恢复为未配置
- `{ "action": "delete" }`：删除非内置模型的同步价目与人工配置；批量包含任何内置模型时整批返回 400，
  即使该内置模型已有人工覆盖也不能删除。删除不影响历史账单，之后可重新添加或选中同步导入

批量更新与审计原子提交，只改所选模型。JSON 字段、类型或价格字符串非法返回 422，Provider、模型 ID、数量、倍率及档位等业务校验失败返回 400

**models.dev 同步**

1. 按 Provider 预览。无该平台价目时手动定价。按模型来源、音频计价条件及上下文阈值导入文本 Token 单价。同档音频与文本输入同价可共用，异价仅允许明确支持独立文本价的平台导入
2. `skipped` 按 `provider/model` 列出价格不全或声明不符的模型。原样提交 `preview`，按 Provider 在 `models` 选 1～10000 项
3. 确认时重新获取价目。未选模型、模型未登记或价目有变返回 400，价目有变须重新预览。来源不可用返回 502，原价不变
4. 仅更新所选模型的来源层，保留人工价和倍率。已同步模型从来源消失则移除该层，回退内置价，无内置价则未配置

### 提示词改写

更新通用设置时须提交有序数组 `promptRewriteRules`，初始值为 `[]`。每条规则包含：

- `name`：必填、非空名称，用作列表标题，不参与匹配
- `providers`：适用上游；省略或空数组代表全部上游，多个平台共用一条规则
- `matchMode`：必填，`prefix` 为字面前缀，`regex` 为正则表达式
- `pattern`：必填、非空匹配内容，可含换行
- `replacement`：替换文本，空字符串删除匹配内容；前缀模式按字面替换，正则模式支持 `$1`、`${name}` 捕获组及 `$$` 字面美元符

两种模式均只匹配系统指令开头。正则采用 Rust regex 语法，`(?s)` 允许点号跨行，`(?i)` 忽略大小写，不支持前后查找和反向引用。非法或超出编译大小限制的表达式不能保存。表达式在设置快照编译时构建，转发复用已编译结果

设置快照按目标上游索引规则，公共规则和限定平台的规则均按原始顺序生效。首条命中即停止，即使替换后内容不变；未匹配的后缀保持原样。上游没有适用规则时直接转发。API Key 使用同一套通用规则

`POST /api/admin/settings/prompt-rewrite/preview` 接收 `{ "rule": <单条规则>, "text": "测试文本" }`，使用同一匹配器返回 `{ "matched": true, "output": "替换结果" }`。预览使用[管理鉴权](#管理接口)，只测试给定规则，不保存规则或检查上游范围、其他规则的优先级

Chat 和 Responses 优先取显式 `instructions`。否则只检查 `messages[0]` 或 `input[0]`，角色为 `system` 或 `developer` 时才匹配。Messages 取 `system`，GenAI 取 `systemInstruction` 或 `system_instruction`。分块内容仅在第一块为文本时改写该块。输入计数使用相同规则，GenAI 完整计数封套以其内层生成请求为准

### Provider 客户端身份

`providerRequestProfiles` 是按 Provider ID 索引的通用配置对象，单次提交和合并后的配置均最多 256 项，每项最多 64 KiB。
更新时省略某项保留原值，对象替换该项，`null` 删除显式选择并使用 Provider 默认值；不清除其他 Provider 的配置。
配置内容由对应 Provider 校验，不包含账号凭据。Key 可通过 `providerRequestProfileOverrides` 整体覆盖所属 Provider 的选择

OpenAI、xAI、Antigravity 的模型请求均按 Key 覆盖优先、其次全局的顺序选择身份。
三个平台的通用配置与 Key 覆盖均支持 `{"mode":"passthrough"}`。选择透传后，网关保留请求中已有的下列字段，缺失时不补发

| Provider | 透传的客户端身份头 |
| --- | --- |
| `openai` | `User-Agent`、`originator`、`version` |
| `xai` | `User-Agent`、`x-grok-client-identifier`、`x-grok-client-version`、`x-grok-client-mode` |
| `antigravity` | `User-Agent`、`X-Goog-Api-Client` |

透传不改变鉴权、Cookie、账号、安装身份、会话隔离、隐私规则和显式中间件的处理。预览返回 `versionSource: "passthrough"` 和 `userAgent: null`。
OAuth 授权链接、令牌续期、额度刷新、订阅和模型目录查询等后台操作不读取 Key 的覆盖。全局选择透传时，这些操作没有入站客户端，使用平台默认身份。其他情况下使用所属平台的全局身份

各 Provider 的选项响应均包含 `globalConfiguration`。支持透传的平台在 `passthroughConfiguration` 返回可直接使用的配置对象。OpenAI 返回六个 `presets`、`maxVersionLag` 和
`recognizedUserAgentPrefixes`。匹配前缀时，OpenAI 从 UA 派生 originator 与 Core 版本，其他自定义 UA 需要提供这两个字段。
xAI 返回 `defaults`，Antigravity 返回 `defaults` 与 `presets`

### OpenAI 上游客户端身份

OpenAI 通用身份默认使用 `MacOS · Desktop · 自动最新`。
模型请求覆盖 HTTP/SSE、WebSocket、Images、Search、视频、Sound 和 Live。后台全局身份还作用于授权链接的客户端参数、
PAT 验证、额度重置卡、资料、头像和定时预热；各端点保留各自的请求头格式。
该配置不覆盖浏览器授权页的 UA，不保证上游登录通知中的设备标签与之相同，也不改变入站客户端版本门禁

自定义配置使用 `{ "mode": "custom", "userAgent": "完整 UA" }`。
已识别的 `Codex Desktop`、`codex-tui`、`codex_exec`、`codex_cli_rs` 前缀由后端解析 `originator` 和 Core `version`，
显式提供的配套字段必须与识别结果一致。未知前缀须另填 `originator` 和 `codexVersion`，这两个字段与 UA 一起发送。
UA 须为 1 至 4096 字节的单行可见 ASCII 文本，首尾不能含空白；`originator` 最多 128 字节，
`codexVersion` 最多 64 字节并须符合 SemVer。自定义配置不要求 Desktop 构建号，也不自动更新

没有 `mode` 字段的预设配置按以下合同解析，可选字段省略或 `null` 时使用所选预设参数：

| 字段 | 取值与语义 |
| --- | --- |
| `client` | 必填，`desktop` 或 `cli` |
| `platform` | 必填，`macos`、`linux` 或 `windows` |
| `versionMode` | 必填，`latest` 或 `fixed` |
| `versionLag` | 仅 `latest` 可选的滞后数量，1～10 的整数；`fixed` 必须省略或为 `null` |
| `cliEntry` | CLI 可选 `tui` 或 `exec`，省略或 `null` 保留 Core 默认身份；Desktop 不接受此字段 |
| `originator`、`osType`、`osVersion`、`arch`、`terminal` | 可选自定义参数，非空、最多 128 字节；只接受可见 ASCII，不能包含括号、分号、反斜杠及首尾空白 |
| `codexVersion` | `fixed` 必填的 Core SemVer；`latest` 必须省略或为 `null` |
| `desktopVersion`、`desktopBuild` | 仅 Desktop 的 `fixed` 模式必填，分别为数字点分版本和数字构建号；CLI 不接受这些字段 |

```json
{ "client": "cli", "platform": "linux", "versionMode": "latest", "cliEntry": "tui", "osType": "Alpine Linux", "osVersion": "3.24.1", "terminal": "xterm-256color" }
```

TUI 默认标识为 `codex-tui`，Exec 为 `codex_exec`，入口后缀使用同一次解析的 Core 版本。
覆盖 `originator` 会更改 UA 产品名前缀和配套头，后缀仍表示所选入口。省略 `osType` 时使用平台名称。
自定义运行环境在自动更新时保持不变。未指定 `cliEntry` 时使用 `codex_cli_rs` 默认值且不添加入口后缀

macOS 的默认系统版本为 `27.2.1`。选择 macOS CLI 预设时，配置包含 `cliEntry: "tui"` 和
`terminal: "Apple_Terminal/488.9"`；已保存的入口和终端配置不随预设变化而改写

`terminal` 填写官方客户端的真实终端标记，如 `iTerm.app/3.5.0`、`vscode/1.99.0`、`Apple_Terminal`、
`Ghostty`、`WindowsTerminal`、`tmux-256color`、`xterm-256color`。省略时使用 `unknown`：
官方 Desktop 由 GUI 启动、无终端环境变量，其 UA 中的终端标记本就是 `unknown`，
因此 Desktop 预设保持默认即可；CLI 预设建议配置真实值，多 Key 可通过各自的画像覆盖差异化

#### 版本选择与自动更新

`versionLag` 让 `latest` 模式跟随官方发布但滞后 N 个已观察版本采用，省略时采用最新版本。
网关将启动种子与检查时核验的版本按时间倒序排列，取第 N 项。可选版本不足时采用最早核验的版本。
版本序列只保存在进程内，重启后从启动种子与制品缓存重新积累

六套预设均支持自动更新：macOS Desktop 支持 arm64，Windows/Linux Desktop 及三套 CLI 支持 arm64、x86_64。
预设接口的 `automaticAvailable`、`reason` 表示当前组合的可用性；自定义架构可能使自动解析不可用。
启动时立即检查官方稳定发布，之后每轮检查完成等待 1 小时再检查。
版本变化后提取并更新画像，失败保留同组合上次有效版本，下一轮重试；固定值不受后台更新影响。
Desktop 从所选平台和架构对应的官方发布包读取应用版本、构建号、Core 版本和 Chromium 主版本。macOS 使用 ZIP，Windows 使用 MSIX，Linux 使用 DEB。
Windows/Linux 通过 ETag 检查更新，未变化时复用已核验版本；CLI 依据官方 npm 稳定标签和对应平台依赖

指定身份时，预览返回 `configuration`、`source`（`global` / `override`）、`userAgent`、解析后的环境和版本字段，
以及 `versionSource`（`official` / `custom`）、`versionLag`、`verifiedAt`、`checkedAt`、`error`。
自定义预览中的 `recognized` 表示是否识别出配套请求头。
`verifiedAt` 只表示版本资料核验，不能代表自定义运行环境或 TLS 已核验；固定版本返回 `null`。
完整自定义配置不携带官方制品核验时间。
客户端画像配置控制应用层请求字段，不切换操作系统的 TLS 实现。默认 HTTP 使用 native TLS，
WebSocket 使用 rustls；配置自定义 CA 时 HTTP 也使用 rustls。TLS 指纹需按实际部署平台与传输路径核验。
版本未变化时只更新 `checkedAt`，保留 `verifiedAt`；缓存续期不改写核验时间。
未完成本次启动检查时 `checkedAt` 为 `null`。非法或当前不可用的选择返回 `400`，保存失败不提交其他修改

指定身份时，Responses 将 HTTP 正文和 WebSocket 帧中已有的字符串 `client_metadata.originator` 同步为本次请求的 `originator`。
预热和精确续接遵循同一规则。透传时保留原值，字段缺失或值不是字符串时不改写

透传时，Responses 保留自动 Desktop Git 上下文中的 `appServerVersion` 和 `appVersion`。指定身份时，已有 `appServerVersion` 同步为 Core 版本，
`appVersion` 同步为 Desktop 版本；CLI 或自定义 UA 未提供 Desktop 版本时使用 `null`。
只处理完整、可解析的自动上下文，保留 Git 状态和普通对话，不补充缺少的版本字段。
会话字段按[会话标识与请求隔离](#会话标识与请求隔离)处理。
上述身份同步不依赖隐私策略开关。显式隐私规则在同步后执行，仍可覆盖最终字段

配置在请求开始时冻结，Provider 首次解析的版本用于该请求的全部重试与换号。
WebSocket 精确续写沿用所属连接；安装身份配置与变更限制见 [Key 客户端身份](#key-客户端身份)

### xAI 上游客户端身份

Grok CLI 通用身份默认使用 `grok-shell / headless / linux / x86_64`，版本自动更新。下表仅适用于指定身份，选择透传时省略这些字段。

| 字段 | 取值与语义 |
| --- | --- |
| `versionMode` | 必填，`latest` 或 `fixed` |
| `clientVersion` | `fixed` 必填 SemVer，最多 64 字节；`latest` 必须省略或为 `null` |
| `clientIdentifier`、`clientMode`、`targetOs`、`targetArch` | 必填，各为 1～64 字节可见 ASCII，不含空白或控制字符 |

```json
{"versionMode":"latest","clientVersion":null,"clientIdentifier":"grok-shell","clientMode":"headless","targetOs":"linux","targetArch":"x86_64"}
```

配置作用于 Client Key 的 xAI 模型请求，影响 `x-grok-client-version`、`x-grok-client-identifier`、
`x-grok-client-mode` 与 User-Agent。
指定身份时，User-Agent 使用 `grok-shell/<版本> (<系统>; <架构>)`，其中 `arm64` 按官方规则展示为 `aarch64`。
`clientIdentifier` 只控制对应请求头，不替换 User-Agent 中的 `grok-shell` 产品名。
每个请求开始时解析并冻结身份，重试和换号沿用该身份；保存后新请求生效，密钥独立配置优先于通用设置

自动版本通过官方 npm 检查稳定版本，周期 24 小时；检查失败保留当前进程最近有效版本，重启以内置基线开始。
固定版本不受后台更新影响。指定身份时，预览返回配置、来源、最终身份字段、`userAgent`、`versionSource`、`verifiedAt`、
`checkedAt` 和 `error`；固定版本不附带官方核验时间。Dashboard 展示已保存的通用身份

### Antigravity 上游客户端身份

`providerRequestProfiles.antigravity` 配置全局画像，Key 可通过 `providerRequestProfileOverrides.antigravity` 覆盖模型请求画像。自动版本示例：

```json
{"client":"desktop","platform":"macos","versionMode":"latest","clientVersion":null,"arch":null}
```

- `client` 为 `desktop` 或 `cli`，`platform` 为 `macos`、`linux` 或 `windows`。可显式选择 `arm64`、`amd64`；`arch: null` 时 macOS 使用 `arm64`，Linux 和 Windows 使用 `amd64`
- `versionMode: "latest"` 使用已核验发布包的版本与 CL。同版本发布新构建时重新核验安装包，成功后切换，失败沿用上次已核验的画像。启动时恢复缓存，无可用画像时先使用内置版本并省略 CL。`"fixed"` 要求 `clientVersion` 为三段数字版本，有对应制品的核验结果时附带 CL。[Google 官方下载](https://antigravity.google/download)
- `systemPrompt` 最长 16 KiB。省略、`null` 或空白时使用默认提示词，选项响应通过 `defaultSystemPrompt` 和 `systemPromptSource` 返回默认模板及其来源（AGY CLI 1.6.3 的个人 OAuth 模式）。原生 OAuth 生成在客户端系统指令前加入该提示词，普通 Chat 使用[提示词改写规则](#提示词改写)

透传可同时设置 `systemPrompt`，项目、型号和许可证仍由所选账号确定。指定身份时，OAuth 模型请求按选中的画像重建 User-Agent，同一请求的重试沿用首次画像。Desktop 使用 `hub`，CLI 使用 `cli` 并携带 `auth_method=consumer`。两者均不继承入站 UA 或 ACP 的 `host_path`。Cloud Code 和 AICode 请求均携带 `X-Aicode-Account-Track: consumer`，按个人账号通道查询和生成。个人 OAuth 画像省略 `datacollection_opt_in`，不修改 Google 账号的遥测设置。授权码交换、导入和续期各自固定当轮的全局画像

OAuth 生成移除入站顶层 `hasFingerprintSet`、`has_fingerprint_set`，保留工具参数及 schema 内的同名字段。两条 OAuth 通道均使用 HTTP/1.1 和 `Accept-Encoding: gzip`，响应上限作用于解压后的内容。预览展示应用层身份，TLS 握手和请求头顺序可能与官方客户端不同。GenAI API Key 上游使用公开模型路径，不应用个人 OAuth 画像

### 账号错误保护

`accountErrorProtection` 是设置替换请求的必填对象，按管理员定义的上游错误规则累计失败，达到阈值后暂停该账号后续调度。
不预设错误类型，不改变原始错误交付、认证与额度状态、重试资格或续接规则，新安装默认关闭且规则为空

| 字段 | 默认值 | 约束与含义 |
| --- | --- | --- |
| `enabled` | `false` | 启用时至少有一条有效规则 |
| `rules` | `[]` | 最多 32 条，任意规则命中后累计同一账号计数 |
| `threshold` | `12` | 2～1,000，按普通请求的实际 attempt 计数 |
| `windowSeconds` | `600` | 60～3,600，每次匹配失败续期的计数有效期 |
| `durationSeconds` | `7200` | 300～604,800，冻结及探测失败后等待的秒数 |
| `probeEnabled` | `true` | 到期后要求探测成功才解除保护 |
| `probeModel` | `null` | 1～128 字符的探测模型名，留空选账号首个可用模型 |

规则形状为 `{ id, name, conditions }`，`id` 必须唯一，`id` 和 `name` 是 1～128 字符的无首尾空白、无控制字符文本。
每条规则有 1～8 个条件，条件全部满足才命中，至少含一个非 Provider 条件。每个条件为
`{ field, operator, values, ignoreCase }`，候选值之间为 OR，`ignoreCase` 默认 `false`

| `field` | `operator` | `values` 内容 |
| --- | --- | --- |
| `provider` | `equals` | Provider 标识 |
| `status` | `equals` | 100～599 的三位数字字符串，如 `"400"` |
| `code`、`type` | `equals` | 原始结构化错误码或错误类型 |
| `message` | `equals`、`contains` | 原始结构化错误信息 |

每个条件有 1～16 个候选值，每个 message 候选最多 1,024 字符，其余最多 256 字符。
规则标识、名称、候选文本与探测模型的 UTF-8 字节总量不超过 64 KiB，超限整次保存失败。
`null` 候选显式匹配字段缺失，与空字符串不同；`contains` 仅支持非空白文本，不接受 `null`。
`equals` 去除两端空白后比较，`ignoreCase: true` 仅忽略 ASCII 大小写，不使用正则或全文响应扫描。
message 的包含比较只检查 UTF-8 安全截断的前 8 KiB，等值比较针对完整字段

HTTP 拒绝使用原始上游状态码；SSE 或 WS 流内失败只使用错误事件明确携带的状态码，没有则缺失，
不会用握手成功的 200/101 或网关投影后的状态补齐。规则不匹配请求正文、普通输出、本地超时、连接失败或插件 RPC 故障。
探测和预热不参与计数，同一 attempt 命中多条规则只累计一次，真实重试属于新的 attempt

完整成功的普通调用清除尚未形成冻结的同期证据，未匹配错误不续期也不清零；计数口径不是严格的“最近 N 秒事件数”。
规则或保护参数改变后重新累计，无关设置变更保留计数。已有冻结保存触发规则与恢复参数，不被后续编辑改写。
无探测时到期恢复，有探测时到期仍阻止调度，探测失败按冻结时的时长顺延。关闭保护或探测后，已有冻结等待当前冷却结束再解除。
保护到期或探测解除不清除独立的上游限流或模型冷却；账号手动恢复沿用强制清除本地状态的语义，使旧在途反馈和旧探测失效

此对象拒绝未知字段

### 会话错误保护

`sessionErrorProtection` 是设置替换请求的必填对象，默认关闭。可与[账号错误保护](#账号错误保护)同时开启，分别配置规则、阈值和冷却时间

| 字段 | 默认值 | 约束与含义 |
| --- | --- | --- |
| `enabled` | `false` | 启用时至少有一条有效规则 |
| `rules` | `[]` | 最多 32 条，条件、候选值及匹配方式与账号保护相同 |
| `threshold` | `3` | 2～1,000，同一会话命中任一规则的实际上游尝试次数 |
| `windowSeconds` | `600` | 60～3,600，每次匹配失败后重新计算有效期 |
| `durationSeconds` | `3600` | 300～604,800，冻结后自动恢复的等待秒数 |
| `message` | `This session is frozen. Try again in {remaining_seconds} seconds` | 1～1,024 个字符，无首尾空白或控制字符。可用 `{remaining_seconds}` 插入向上取整的剩余秒数 |

规则文本和提示合计不超过 64 KiB。对象拒绝未知字段，恢复不需要探测。
修改提示保留原倒计时，改变规则、计数参数、冷却时长或开关后使用新策略重新累计

仅适用于 Responses 普通 HTTP、流式 HTTP 和 WebSocket 的每次 `response.create`。
按客户端 API Key 记录 ID 和逻辑 `session_id` 共同隔离，同一根会话的子线程共享计数，换模型或换上游账号不会重置。
沿用账号绑定的会话识别，优先使用当前帧的元数据。缺少有效会话 ID、预热请求不参与保护，不按 IP 或提示缓存键推断会话

一个上游尝试命中多条规则只计一次，实际重试单独计数。未匹配错误不改变计数，成功完成会清除本次观察到或写入的未冻结计数。
达到阈值的请求停止重试与换号，仍按原有错误合同返回。冻结期间的后续请求在调度前被拒绝，重复请求不延长倒计时

- HTTP 返回 `400`，包括尚未开启事件流的流式请求。`Retry-After` 为剩余秒数
- WebSocket 返回 `type: "error"`、`status: 400` 和 `headers["retry-after"]`，连接可继续使用
- 两种返回均包含 `error.type = "invalid_request_error"`、`error.code = "session_frozen"` 和替换后的 `error.message`

### Windows 客户端下载

Windows 离线包接口固定解析 Microsoft Store Product ID `9PLM9XGG6VKS` 的 Retail 包，不接受调用方提供
产品 ID、上游地址、ring 或文件名。后端只返回通过包名、架构、Microsoft CDN host/path、scheme 和失效
时间校验的 `x64` / `arm64` MSIX 直链，不代理安装包字节。Store 内容通道返回 HTTP/80 临时地址时保留
原始 scheme，不强制改写为该 host 不保证支持的 HTTPS。动态链接不足 10 分钟即失效时不会下发；某个架构
解析失败时只将该架构降级到 OpenAI 官方 HTTPS 稳定 MSIX，并通过 `warning` 说明。Store 解析最多等待
30 秒，官方回退包通过最多 3 秒的 HEAD 请求补充大小，大小查询失败不影响下载地址。响应形状为：

```json
{
  "resolvedAt": "2026-09-01T06:30:00Z",
  "cached": false,
  "warning": null,
  "packages": [
    {
      "architecture": "x64",
      "source": "microsoft_store",
      "version": "26.825.6671.0",
      "fileName": "OpenAI.Codex_26.825.6671.0_x64__2p2nqsd0c76g0.msix",
      "sizeBytes": 780402688,
      "downloadUrl": "http://dl.delivery.mp.microsoft.com/filestreamingservice/files/...",
      "expiresAt": "2026-09-01T07:30:00Z"
    }
  ]
}
```

`source` 为 `microsoft_store` 或 `official_openai`。Store 的四段 package version 只用于下载展示，不参与
Desktop 三段 SemVer 门禁，也不会自动回写最低版本设置。门禁规则见
[鉴权与公共约定](#1-鉴权与公共约定)，解析器职责见 [架构文档](architecture.md#11-生命周期安全与恢复)

## 9. 备份

`/api/admin/settings/backups/*` 沿用管理响应约定、camelCase 和 `Cache-Control: no-store`

`.sql.gz` 包含账号、Key、设置、插件、已用额度、按平台发布的小时用量汇总与插件维护的聚合贡献，排除请求明细和诊断、审计日志。[仅离线恢复](../deploy/README.md#备份内容与限制)。统计重建中或时间桶未发布完返回 `backup.analytics_not_ready`，就绪后重建备份

| 方法 | 路由 | 请求 | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/settings/backups` | 无 | 读取存储配置、密钥配置状态、验证状态与调度配置 |
| `POST` | `/api/admin/settings/backups/storage/update` | S3 配置 | 更新存储配置；`secretAccessKey` 为空字符串会校验失败 |
| `POST` | `/api/admin/settings/backups/storage/test` | `{ storageRevision }` | 测试已保存的存储配置（Put/Head/Get/Delete 探针） |
| `POST` | `/api/admin/settings/backups/schedule/update` | 调度配置 | 更新 Cron 与保留策略 |
| `GET` | `/api/admin/settings/backups/records` | 查询参数 | 分页查询备份记录 |
| `POST` | `/api/admin/settings/backups/create` | `{ expiresInDays? }` | 创建手动备份，返回 `202 Accepted`；`expiresInDays` 为过期天数（0 或缺省表示不过期） |
| `POST` | `/api/admin/settings/backups/download-url` | `{ backupId }` | 仅 `completed` 可下载，返回 `{ url, fileName, expiresInSeconds }`，预签名地址 5 分钟有效 |
| `POST` | `/api/admin/settings/backups/delete` | `{ backupId }` | 请求删除（进入 `deleting`，由 Worker 收敛硬删除） |

### 备份设置与存储验证

读取与保存共用以下设置响应字段：

```text
storageRevision, endpoint, region, bucket, accessKeyId, secretConfigured, prefix,
forcePathStyle, verified, scheduleEnabled, cronExpression,
retentionDays, retentionCount, nextRunAt, nextRunAtDisplay,
lastVerifiedAt, lastVerifiedAtDisplay, updatedAt, updatedAtDisplay
```

更新存储请求字段：

```text
storageRevision, endpoint, region, bucket, accessKeyId, secretAccessKey, prefix, forcePathStyle
```

`secretConfigured` 表示是否已保存 Secret。首次配置和轮换时提交非空 `secretAccessKey`，省略该字段保留原值。保存须携带读取时的存储版本，版本过期返回 `409`。已有备份记录时，endpoint/region/bucket/forcePathStyle 不允许变化（存储身份锁定，`409`）；只允许轮换凭据与修改 prefix

保存相同配置保留验证状态、定时计划及配置版本。存储配置实际变化时，会同时使验证失效、暂停定时计划并清空下次运行时间；连接测试通过后需重新启用计划

### 调度与保留策略

更新调度请求字段：

```text
storageRevision, scheduleEnabled, cronExpression, retentionDays, retentionCount
```

`cronExpression` 为 5 段格式，按部署 `host.timezone` 解释；不存在的本地时刻跳过，重复时刻只执行较早一次。
调度时区没有独立请求字段。`retentionDays`/`retentionCount` 为 0 表示禁用对应清理。启用计划时，存储版本必须匹配且已通过连接测试，否则返回 `409`

### 备份记录与到期时间

记录列表从 `page=1` 开始，`pageSize` 默认 20，范围为 1–200。可用 `status` 和 `trigger` 筛选。
`status` 可取 `queued/dumping/uploading/completed/failed/deleting`；`trigger` 可取 `manual/scheduled`。记录响应字段：

```text
id, triggerKind, status, scheduledAt, objectKey, sizeBytes, sha256, attemptCount,
errorCode, errorMessage, startedAt, completedAt, expiresAt, createdAt, updatedAt
```

记录中的时间点同时返回对应的 `*Display` 字段

`expiresAt` 从 `createdAt` 起算，手动备份使用 `expiresInDays`，计划备份使用入队时的 `retentionDays`。天数为 0 时 `expiresAt` 为 `null`，到期后由 Worker 删除。手动备份的到期时间超出可表示范围时返回 `400`，入队时存储版本已变化则返回 `409`

### 连接测试与失败处理

连接测试返回以下字段

```text
{ storageRevision, ok, stage, code, message }
```

`stage` 为 `putObject/headObject/getObject/deleteObject`。请求版本已过期或成功探测后版本已变化时返回 `409`。成功响应中的 `ok: true` 表示服务端已为该存储版本记录验证时间

备份失败按 HTTP 状态处理：

| HTTP | 场景 |
| --- | --- |
| `400` | 备份配置组合、Cron 表达式或保留期限无效 |
| `404` | 备份记录不存在 |
| `409` | 已有活跃任务、状态冲突或存储身份锁定 |
| `422` | 分页参数越界、`status` 或 `trigger` 值无效，或对象存储字段校验失败 |
| `502` | S3 兼容服务返回无效或失败响应 |
| `503` | PostgreSQL、`pg_dump` 或对象存储暂不可用 |

审计动作：`backup.s3_config_updated`、`backup.s3_connection_tested`、`backup.schedule_updated`、`backup.created`、`backup.download_url_created`、`backup.delete_requested`。审计详情与记录表均不保存 Secret、数据库连接串或预签名 URL query

## 10. Dashboard、用量与错误

[查询范围](#用量查询范围) · [实时队列](#实时队列) · [趋势](#dashboard-趋势指标) · [容量](#dashboard-容量与账号用量) · [请求筛选](#请求字段与筛选) · [错误来源](#请求错误与来源) · [统计口径](#记录范围与统计口径) · [耗时](#请求耗时与上游性能) · [诊断导出](#诊断与恢复关联) · [费用](#费用与服务档位)

当前账号摘要的 `upstream` 同账号列表，`planType` / `planTypeDisplay` 为原生订阅。历史记录取请求时身份与订阅快照

| 方法 | 路由 | 说明 |
| --- | --- | --- |
| `POST` | `/api/admin/queues` | 按 ID 批量读取内置账号的[实时队列](#实时队列)，只读 |
| `GET` | `/api/admin/dashboard/summary` | Dashboard 汇总；支持 `kind` 与统一时间范围参数 |
| `GET` | `/api/admin/dashboard/trend` | Dashboard 趋势；`kind=usage\|latency\|errors` |
| `GET` | `/api/admin/usage/records` | 请求记录分页列表 |
| `GET` | `/api/admin/usage/records/detail` | 按 `id` 查询请求详情 |
| `GET` | `/api/admin/usage/records/summary` | 按时间和可选 `provider` 汇总，不接受明细列表的模型、Key 或状态筛选 |
| `GET` | `/api/admin/usage/insights/overview` | 完整用量洞察 |
| `GET` | `/api/admin/usage/insights/health` | 请求健康 |
| `GET` | `/api/admin/usage/insights/performance` | 响应性能；`metric=latency\|firstToken\|throughput\|load` |
| `GET` | `/api/admin/usage/insights/cost` | 成本效率；`metric=cost\|savings\|cache` |
| `GET` | `/api/admin/usage/insights/diagnostics` | 按维度聚合诊断 |
| `GET` | `/api/admin/operations/errors` | 运维错误分页列表 |
| `GET` | `/api/admin/diagnostics/export` | 按 `requestId` 或 `errorId` 下载诊断 ZIP 附件 |

### 用量查询范围

| 入口 | 平台范围 |
| --- | --- |
| `/api/admin/dashboard/*` 与 `/api/admin/usage/*` | 只含明确归属宿主已注册内置平台的请求和用量 |
| [Key 自助页](#key-用量与客户端配置)与管理端的[单个 Key 统计](#统计与窗口对齐) | 请求统计仅含当前 Key 的内置平台用量。[额度概览](#额度窗口与手动重置)按该 Key 的跨平台账本显示 |
| [独立 Provider 的业务页面](plugins.md#独立-provider) | 插件的用量查询默认只看当前实例，插件可显式选择其他范围 |
| `/api/admin/operations/errors` | 内置平台错误和[独立系统事件](#运维错误详情) |

管理端和 Key 自助接口由服务端固定范围，分页、总数、详情与汇总使用相同规则。未选定平台的请求、未知平台和缺少平台归属的聚合贡献不计入内置用量。`/api/admin/usage/*` 查询的单次时间跨度最多 366 天，不限制历史起点。`provider` 只能进一步缩小查询范围

Dashboard、用量汇总与热点诊断的平均延迟只计入有延迟记录的样本，包含零毫秒。结果舍去不足一毫秒的部分，无样本时数值为 `null`。
用量汇总的 `averageLatencyMsValue` 返回该数值，`averageLatencyMs` 提供格式化文本

### 实时队列

`POST /api/admin/queues` 接收 JSON 对象。可传 `accountIds`、`clientKeyIds` 中的一个或两个数组，合计 1 至 200 个 ID。使用 ID 查询，无需传入密钥原文。响应的两个数组各自保持输入顺序，未查询的一侧为空数组

请求示例

```json
{"accountIds":["acct_example"],"clientKeyIds":["key_example"]}
```

响应示例

```json
{
  "accounts": [
    {
      "accountId": "acct_example",
      "ordinary": {"waiting": 2, "inFlight": 4},
      "reserved": {"waiting": 0, "inFlight": 0}
    }
  ],
  "clientKeys": [
    {"clientKeyId": "key_example", "waiting": null, "inFlight": null}
  ]
}
```

`ordinary` 和 `reserved` 分别对应账号普通池和 Guardian 预留池。`waiting` 统计仍持有队位的请求，包括队首。`inFlight` 统计有效租约。单机读取当前进程的队位，集群读取各实例共享的有效队位

原生管理接口只返回内置账号的实际计数。没有队位或租约时相应计数为 0，计数不可读时为 `null`。其他账号或找不到的账号保留 ID，两个池的计数均为 `null`。Key 并发名额由所有平台共享，`clientKeys` 中的 `waiting` 和 `inFlight` 均为 `null`

使用插件身份的[内部队列查询](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#实时队列)可读取所查账号和 Key 的完整计数

各项独立读取，不能据此保证下一次请求能立即获得名额。账号上限见[并发容量与明细](#并发容量与明细)，等待上限见[并发与排队](#并发与排队)，分组容量见[账号分组](#6-账号分组)，历史等待耗时见[并发负载](#并发负载)

### Dashboard 趋势指标

趋势摘要 `summary[]` 返回稳定的 `metric`、展示数值 `value` 和可空的 `ratio`，指标名称由前端本地化

| kind | metric |
| --- | --- |
| `usage` | `inputTokens`、`outputTokens`、`cachedInputTokens` |
| `latency` | `firstTokenP95Ms`、`latencyP95Ms`、`outputThroughputP50` |
| `errors` | `errors`、`successRate`、`requests` |

调用方使用 `metric` 标识系列，字段顺序和展示文本不能作为标识

`kind=latency` 时，首页汇总和趋势接口的 `summary[]` 按整个查询区间的有效样本计算首 Token P95、总耗时 P95 和输出速率 P50，与相同时间范围、未筛选平台的响应性能卡片口径一致。折线上的每个点只统计对应时间桶内的样本

`points[]` 提供趋势图与首页卡片使用的请求数、Tokens、缓存比例、错误数、成功率、
`latencyValue`、首 Token P95、总延迟 P95 和输出吞吐 P50，以及时间标签与展示值
请求并发与内部调度等待通过 `/api/admin/usage/insights/performance?metric=load` 查询

### Dashboard 客户端身份

`wireProfiles[].attributes[]` 返回稳定的 `key` 和 `value`，字段名称由前端本地化

- `client_identifier`：上游客户端标识
- `client_mode`：客户端运行模式
- `token_auth`：认证协议
- `version_policy`：版本选择策略，值为 `fixed`、`latest` 或 `passthrough`。透传时没有固定的 UA、版本或发布资料

页面按 `key` 取值；状态判断使用原始值，不依赖界面译文

Antigravity 的 `client_identifier` 与实际 User-Agent 共用产品标识，格式为 `antigravity/{hub|cli}/{version}`；`target` 返回系统与架构，未携带的系统版本和终端为空

Antigravity 的 `version` 是生效版本，`release.latestVersion` 是最近发现的官方版本。`verifiedAt` 记录生效画像所用制品的核验时间，没有对应记录时返回 `null`

### Dashboard 容量与账号用量

`poolSummary` 与账号列表使用同一套互斥状态。当前凭据下的有效模型限流和模型组额度拒绝计入 `rateLimited`，优先于正常和额度暂停，低于停用、凭据错误和额度耗尽

`cards.credentials` 的可用和不可用账号数与 `capacityInfo` 都按整号状态计算。仅部分模型或模型组受限时，账号仍可用并保留槽位。因此 `availableValue` 可能高于 `poolSummary.normal`

Dashboard 的 `capacityInfo` 统计普通容量，不含独立审批池；`maxConcurrentPerAccount` 为默认账号并发上限，`0` 表示不限制。
`capacityInfo.totalSlots` 为 `number | null`；可用账号池含无限并发账号时为 `null`，此时 `availableSlots` 也为 `null`。
`usedSlots` 仍表示实际在途数，Redis 不可用时为 `null`；没有可用账号时 `totalSlots` 为 `0`

Dashboard 的 `accountUsage[]` 返回稳定指标 `metric=requests|tokens`、可空原始数值 `metricValueRaw` 和
可空 RFC3339 `lastUsedAt`；前端负责指标名称和数字本地化，相对时间按[页面时间合同](#页面时间合同)翻译 `lastUsedRelative`。
`requests` 使用代表性额度窗口的本地请求数，`tokens` 使用今日 Token；未知数值为 `null`，零值保留 `0`

`accountUsage[].notes` 为账号当前备注，无备注时为 `null`

`usageWindow` 复用账号额度窗口合同，缺失额度事实时为 `null`；窗口标签、百分比、触顶状态、重置时间
和本地用量由 Provider/Admin 投影。套餐缺失不表示免费套餐，显示时舍入的百分比不用于判断触顶

滚动窗口使用相应时间范围的本地用量，独立于 Dashboard 的今日统计范围

### 请求字段与筛选

Dashboard 默认 `period=today`，用量、诊断和错误查询默认 `period=7d`，范围参数遵循[页面时间合同](#页面时间合同)。
Dashboard 返回原始 `asOf` 及 `asOfDisplay`，作为当前数据的查询锚点

请求明细列表接受 `currentPage`、`pageSize`、时间范围、`provider`、`clientApiKeyName`、`accountSearch`、`model`、`status` 和 `errorOrigin`。
汇总和洞察接受时间范围与 `provider`；性能和成本另要求 `metric`，诊断另接受 `dimension`、`model` 和 `statusCode`。
各接口拒绝未知参数，明细筛选不改变顶部统计范围

请求列表的 `status` 可取 `success`、`error`、`all`，默认 `success`，未知值返回 `422`。
`success` 沿用成功用量记录范围，`error` 包含最终 `failed`、`incomplete` 的请求，
`all` 合并成功用量记录及全部非成功请求，包括执行中和已取消请求。每个请求只返回一行，
重试中间错误不改变请求最终分类；`logicalOutcome` 保留真实结果。状态筛选只影响明细列表，
不改变顶部统计，独立运维事件仍通过 `/api/admin/operations/errors` 查询

当 `status=error` 时，可传 `errorOrigin=upstream|proxy|connection|unknown` 筛选错误来源。
省略时包含全部来源。筛选与列表、详情共用下述来源规则，并在统计总数和分页前与其他明细条件一同生效。
`status=error` 时来源值无效返回 `422`。在 `success`、`all` 或省略状态时携带 `errorOrigin` 返回 `400`

#### 请求错误与来源

请求列表的 `errorCode` 保留已记录的错误码，`errorMessage` 是最终失败的安全摘要，例如账号额度耗尽或模型容量不足。两者各自缺失时为 `null`。
`clientStatusCode` / `upstreamStatusCode` 分别提供已记录的客户端与上游状态码，未记录时为 `null`。
HTTP SSE 请求可能在返回 HTTP 200 后流内失败；WebSocket 已升级时，客户端错误状态码不代表 HTTP 握手状态或 WebSocket 关闭码。
两侧状态码不互相替代，也不覆盖 `logicalOutcome`

请求列表与详情的 `errorKind` 记录失败原因，使用小写蛇形命名。网关选号时额度耗尽为 `account_pool_quota_exhausted`，Provider 账号额度耗尽为 `quota_exhausted`，请求频率受限为 `rate_limited`。
Client Key 的频率、并发和费用预算限制分别记为 `key_rate_limited`、`key_concurrency_limited` 和 `budget_exhausted`。发生在[平台选定前](#记录范围与统计口径)的准入拒绝不进入原生列表。
Key 队列已满和排队超时分别记为 `key_concurrency_queue_full`、`key_concurrency_queue_timeout`。
账号排队使用 `concurrency_queue_full`、`concurrency_queue_timeout`。客户端错误码见[并发与排队](#并发与排队)

| 字段 | 取值依据 |
| --- | --- |
| `websocketCloseCode` | 仅已存关闭帧的数字码，与上游 `errorCode` 分开 |
| `continuationUnavailableReason`、`upstreamConnectionExitReason` | 已存续接与连接退出原因。缺失为 `null`，不按文案推断 |
| `recovered` | 已关联后续成功请求，不改变原 `logicalOutcome` |
| `errorOrigin` | 管理端按下表标记错误位置，不判责，不改执行分类、重试或原错误 |

列表与详情均优先采信已存上游错误对象中的非空 `code`、`type` 或 `message` 字符串。客户端 HTTP 状态及摘要不作依据

| 位置 | 证据 |
| --- | --- |
| `proxy` | 本地内部错误、模型选路或准入拒绝。原生续接发送前超限标记 `continuationUnavailableReason=transport_payload_too_large` |
| `upstream` | 上游权限或模型容量拒绝 |
| `connection` | 连接类错误须结合退出原因判断 |
| `unknown` | 证据不足，包括只有 `invalid_request`、`rate_limited` 或 `timeout` 等多来源分类 |

退出原因区分本地取消或回收、上游响应、传输异常与收发超时。`message_too_big` 仅指收到上游 close 1009，不与本地发送前超限混用

`upstreamError` 仅在请求详情返回，从已保存的上游 JSON 投影 `code`、`errorType`、`message`、`param`，
或 WS 关闭帧的 `closeReason`、`lastEventType`；不重新分类错误，也不包含原始请求、任意响应头或本地原因链。
缺失、非 JSON 或未识别的结构返回 `null`，完整受控诊断通过诊断包获取。
详情的 `message` 是网关摘要，不等同于上游 `upstreamError.message`；
列表的 `upstreamErrorMessage` 优先取上游消息，其次取 WS 关闭原因，两者缺失时为 `null`。
列表与详情的 `retryAfterMs` 是已记录的重试等待毫秒数，未记录时为 `null`

详情 `attempts[].downstreamCommitted` 为 `true` 时表示已开始客户端响应，为 `false` 时表示未开始。
中间尝试的运维事件未保存交付边界，返回 `null`；不能据此推断客户端尚未收到响应

#### 诊断维度与重试指标

诊断 `dimension` 可取 `model`、`account`、
`apiKey`、`provider`、`transport`、`failureClass`、`status`。诊断按请求量降序返回最多 100 项，
同请求量按维度标识稳定排列

`requestShare` 的分母为该维度筛选后、截取前的全部请求数；`failureClass` 只在带错误类型的请求内计算占比
`retryCount` 为额外执行尝试次数之和，`retryRate` 为发生过重试的请求数占该组请求数的比例，同一请求多次重试只计一次

#### 账号与密钥快照

使用记录列表和错误排查列表的 `accountPlanType` / `accountPlanTypeDisplay` 来自记录保存的账号订阅快照。
Antigravity 在请求时记录已观测到的官方 `paidTier.description` 或 `tierDisplayName`，缺少描述时为 `null`，不根据历史等级 ID 补写套餐名称
账号维度诊断按账号 ID 分组，`name` 依次取最近请求快照的账号名称、邮箱和账号 ID，`accountEmail` 返回快照邮箱，其他维度为 `null`。
账号维度诊断使用该账号最近请求的订阅快照，并通过 `authenticationKind` 返回同一请求的认证类型快照；未保存的字段为 `null`，非账号维度的认证类型为 `null`

管理端请求列表及 Dashboard 最近请求中的 `accountNotes` 来自请求保存的账号备注快照，未保存时为 `null`

请求列表、Dashboard 最近请求及账号维度诊断的 `accountUpstreamPeer` 来自账号当前的互联摘要，
已发现且有观测时间时为 `true`，尚未识别成功时为 `false`；摘要缺失、账号已删除或读取失败时为 `null`。
该字段仅供 CPR 标识展示，不写入历史快照，非账号维度诊断为 `null`

`/api/admin/usage/records` 与 `/api/admin/operations/errors` 的 `clientApiKeyName` 来自请求保存的 Key 名称快照，
未保存时为 `null`，不影响记录返回，不包含密钥原文

改名、修改订阅或删除配置不改变已保存的快照。补录的 Key 名称和订阅反映补录时的配置，无法确定的值为 `null`

#### 运维错误详情

有请求关联时，运维错误只返回内置平台请求及其范围内的事件。没有关联请求时，保留内置平台事件和 `admin`、`health`、`worker`、`system_update`、`core`、`store` 的独立系统事件。独立系统事件没有平台、账号或上游业务信息

运维错误记录的 `errorDetails` 为受控诊断文本，无详情时为 `null`。
错误来源快照以 JSON 文本保存：`causes.messages` 按外层到内层排列本地原因，`causes.truncated`
标记来源链截断；存在附属清理失败时，`causes.cleanup` 保存各自的原因快照。
`upstream` 保存上游正文，`redacted` 标记令牌等敏感上下文的移除；没有对应来源时为 `null`。
稳定错误分类、原始上游 code 和该详情分别保留，不以公共错误文案代替原始原因。
详情不出现在 Key 用量接口和普通错误响应中；[诊断导出](#诊断与恢复关联)在服务端重新脱敏后包含已存详情。
记录仍受异步观测写入与保留周期约束

#### 模型与文本筛选

管理端请求列表与详情保留 `requestedModel`（客户端请求）与 `upstreamModel`（网关发送）

请求明细的 `clientApiKeyName` 匹配 Key 名称，`accountSearch` 匹配账号名称或邮箱。
这些筛选仅使用历史快照，可与时间、状态等条件组合。`model` 匹配请求模型或上游模型。以上文本筛选均按区分大小写的字面量包含匹配，`%`、`_` 和 `\` 按普通字符处理

运维错误列表的 `search` 使用字面量包含匹配，`%`、`_` 和 `\` 按普通字符处理，不支持密钥值或可见前缀搜索。
运维错误列表的 `statusCode` 匹配客户端或上游状态码。`clientStatusCode` 和 `upstreamStatusCode` 各自匹配指定一侧，同时提供的条件须全部满足。
请求详情通过 `/api/admin/usage/records/detail?id=...` 查询

### 卡片洞察查询

请求健康、响应性能、成本效率与热点诊断分别查询自己的路由；性能和成本按选中的 `metric` 查询，诊断按 `dimension` 查询。
各分项接口均支持时间范围和平台筛选。诊断的 `provider` 维度按实际路由平台分组；
模型项的 `providers` 列出当前筛选范围内出现的平台，同名模型合并为一行。账号项返回所属平台和当前自定义图标 `platformIcon`，未设置时使用平台默认图标。
`overview` 返回完整洞察，管理端卡片使用分项接口

健康、性能与成本接口返回 `analytics`、`granularity`、`metric` 和 `data`。
健康的 `metric` 固定为 `health`，`data` 含健康摘要和趋势；性能与成本的 `data` 含 `summary` 和 `points`，
每个点包含 `bucket`、`label`、`requestCount` 和所选指标的 `value`。缺失样本保留 `null`，不填充未查询指标

性能摘要与趋势分别返回总耗时分位数、首 Token 分位数、吞吐分位数或负载指标；只有 `metric=load` 读取请求并发。
成本的三个选项共用费用、节省、溢价、每次成功请求费用和覆盖率摘要，趋势分别返回实际与无缓存估算费用、缓存节省或缓存比例。
缺少 `metric`、选择其他卡片的指标或传入未知指标均返回 `400`

### 记录范围与统计口径

管理端请求列表与首页最近请求的 `quotaCreditsUsed` 根据历史响应判断。OpenAI 成功推理的活动额度桶明确耗尽、禁止继续使用套餐且点数可用时标记为 `true`。预热、失败或缺少依据时为 `false`。该标记不提供单次扣点金额

OpenAI 推理强度 `reasoningEffort` 优先取 `input` 中最后一条 `type: "configuration_update"` 项的 `reasoning.effort`，
原生续接未再次更新时沿用已关联响应的配置，否则取请求顶层 `reasoning.effort`。
网关未持有的续接历史无法用于推断档位

Antigravity 的 `reasoningEffort` 优先记录客户端显式档位；请求没有自定义思考配置时，使用实际选中账号的体验目录 `generationConfig.thinkingConfig.thinkingLevel`，不按模型名称或后缀推断。目录新增的有效档位保留并统一为小写，缺失时保持未知；换号或换模型重试按本次目录重新确定默认值。只给思考预算的请求不虚构对应档位。历史请求不以当前目录回填。

管理端和 Key 用量日志优先展示 Codex 主线程的 `reasoningPreset`，子代理和无预设的请求展示 `reasoningEffort`。
预设取自 `x-codex-turn-metadata` 的 `reasoning_effort`，识别 `ultra` 和 `persistent`，WebSocket 优先取当前帧。
缺少或无法识别所选档位时，预设为 `null`，不从请求强度或历史消息推断

Messages 推理强度取请求顶层 `output_config.effort` 的非空字符串，保留客户端设置的档位。
未显式设置时保持未知，不根据 `thinking.budget_tokens` 或模型默认值推断；该记录不代表上游最终执行的档位

#### 成功率与错误归类

首页趋势、请求健康与热点诊断统一口径：错误为服务失败与未完成之和，成功率为 `成功 /（成功 + 错误）`
已恢复记录、客户端取消与调用方错误不计入，进行中不参与比例；调用方错误仅指失败终态的 4xx，不含取消请求的 499
无有效样本时，成功率与错误率返回 `null`，趋势线保留断点
请求健康保留各终态的独立计数，热点诊断的 `errorCount`、`errorRate` 使用相同口径，中间尝试失败不重复计入
`completionRate` 表示成功或失败终态占总请求的比例，`nonCompletionCount`、`nonCompletionRate` 表示取消与未完成的数量及其占总请求的比例
健康时间线以 15 分钟分桶，可用性不低于 95% 且有效样本不少于 10 个时显示稳定
没有成功且服务失败与未完成合计不少于 3 个时显示不可达，其他不足 10 个有效样本的时段显示低样本
有效样本为零时显示无有效样本，尚未到达的时间格显示未来

内置平台请求在准备阶段未选到账号、失败、超时或取消，可能产生零次尝试的记录。此时账号和上游传输为空。已登记的尝试即使没有收到首个上游事件也计入尝试次数

外部请求因 Key 频率超限、并发已满且关闭排队、队列已满或排队超时返回 `429` 时，网关会记录一次准入拒绝。
此时尚未选定平台，原生用量和运维错误列表均不展示该请求。可按[部署排障步骤](../deploy/README.md#请求错误排查)核对入口响应和日志。
受信插件可通过[用量服务](../backend/crates/gateway-plugin/sdk/docs/usage-data.md)在全平台范围查询这些记录

其余执行会话前的拒绝仅记录为运维错误。HTTP 鉴权、解码、未知路由、方法错误和
请求中间件提前失败使用 `api/http_ingress`。路由、权限、取消与其他准入拒绝由 Core 记录。`api/http_ingress` 和未选定平台的 `request_entry/reject` 均不进入原生运维错误列表和诊断导出。
HTTP 入口事件的摘要只含方法、路由模板、状态、原因码和已知参数路径，不保存请求正文、查询串或凭据。
这些记录均为 best-effort；异步投影仍可能延迟或丢弃

#### 并发负载

性能洞察的 `performance.load` 和 `performance.points[].load` 使用相同的负载结构，分别表示查询范围汇总与时间桶指标：

| 字段 | 含义 |
| --- | --- |
| `averageConcurrency` | 按有效时长加权的平均请求并发 |
| `peakConcurrency` | 最大重叠请求数 |
| `admissionDecisionP95Ms` | 准入判定耗时 P95，单位毫秒，无样本为 `null` |
| `accountSelectionWaitP95Ms` | 账号选择等待耗时 P95，单位毫秒，无样本为 `null` |

并发按逻辑请求的执行区间计算，排除 Key 准入阶段的限流拒绝，不因重试 attempt 重复计数。
区间从 `started_at` 到 `completed_at`，执行中请求按查询范围末端仍在处理计算；与时间桶重叠的请求参与该桶，
平均值按重叠时长加权，峰值取桶内最大重叠请求数，无请求的时间桶为零。全范围平均按有效查询时长加权，峰值取各桶最大值

汇总与洞察中的请求数与 outcome 分布覆盖筛选范围内全部请求；token、缓存、延迟与成本聚合仅统计
已完整交付客户端的成功推理响应。内置平台成功完成的 `count_tokens` 请求在未上报费用时计入 `costCoverage.notBillable`，保留请求次数，返回的输入计数不计入推理 Token 消耗或额度预测。明确上报的费用按原值统计。

OpenAI 的 `generate: false` 连接与上下文准备记录归类为
`requestKind: "prewarm"`，不进入用量列表、账号用量或额度预测的 Token / 费用覆盖统计，但仍可按
请求 ID 读取审计详情，响应中的额度观测仍可用于预测配对。此分类以实际 `generate` 字段为准，
不能仅凭客户端的同名 metadata 或输出 Token 为零排除普通推理；其他 Provider 不套用该规则

#### 请求耗时与上游性能

`latencyMs` 从模型执行会话开始计到终结，包含账号选择、重试及流交付等待，不包含此前的入口解析、路由和准入。
`firstTokenLatencyMs` 与它使用同一计时起点，首字边界由 Provider 协议定义。
OpenAI Responses 在 HTTP SSE 收到首个非空且非 `[DONE]` 的 `data` 载荷、
或 WebSocket 收到首个非空响应消息时记录首字，不要求实际输出内容；
xAI 采用首个非空文本、推理或工具参数输出。对应事件缺失时保留未知，不用其他事件补齐首字。
请求级首字统一通过 `firstTokenLatencyMs` 返回，由前端格式化。
`latencyDetails` 的首事件、首推理和首正文时间也使用请求级起点，首推理与首正文仍要求实际内容，
连接、响应头等传输阶段耗时独立计量，不能直接相加作为总耗时

`latencyDetails.upstreamResponseMs` 是上游返回的本次响应耗时，与网关请求计时独立。
OpenAI 仅使用同一条 `response.completed` 中的 `created_at` 与 `completed_at` 时间差，
将秒转换为毫秒保存，不拼接前导事件、会话累计计时或本地观测。
字段缺失、时间倒序或时间跨度为零时保持缺失；未采集官方计时的记录不会用网关耗时补齐。
返回整数秒时间戳时，短请求受秒级取整影响，不能用毫秒单位推断来源具有毫秒精度

`latencyDetails` 还可包含以下上游性能指标，单位为毫秒，保留上游返回的小数。
OpenAI 从当前响应的 `responsesapi.websocket_timing.timing_metrics` 读取，
客户端可在 WebSocket 握手时发送 `x-responsesapi-include-timing-metrics: true`。
网关保留客户端的开关值，默认不主动添加该请求头。
各字段独立可选；响应开始前、终态后的计时和明确属于其他响应的事件不写入当前请求，重试时清空

计算 API 开销和引擎耗时时，`critical_path` 须满足 `scope=response`、`coverage=complete` 和
`boundary_type=actionable_output_item_done`。API 开销为 `responses_pre_inference_ms` 与
`responses_other_ms` 之和，缺失分项不按零补齐。外层 `logical_turn` 累计时间不进入请求指标

模型首字、模型生成和首个可见输出前的推理时间要求 `timing_metrics.response_id` 匹配当前已完成的响应。
模型首字和生成要求单个 `response.created` 及响应级 `critical_path` 中的单次引擎调用，
即使缺少可操作输出边界也可采集。首个可见输出前的推理时间独立取自版本 1 的完整
`pre_visible_inference`，边界为 `first_output_text_or_refusal`。重复上报的同一组指标或非法时间不展示

| 字段 | 上游口径 |
| --- | --- |
| `upstreamApiOverheadMs` | API 排除引擎与客户端工具时间后的耗时 |
| `upstreamEngineMs` | 响应级引擎耗时，取完整 critical path 的墙钟时间或直接返回的 Engine Service 时间 |
| `upstreamModelTtftMs` | 模型首字耗时，取 `engine_iapi_total_ms` 减去 `sampling_and_stream_total_ms` |
| `upstreamModelGenerationMs` | 模型生成耗时，取 `sampling_and_stream_total_ms` |
| `upstreamPreVisibleInferenceMs` | 首段可见文本或拒绝前的推理耗时，取 `engine_service_ttft_ms` 与 `engine_service_sampling_ms` 之和 |

以上指标按上游内部口径展示，不相加重建总耗时，不替换请求级 `firstTokenLatencyMs`。
它们仅补充性能诊断，不改变列表与聚合统计的速率分母

上游平均速率为 `outputTokens × 1000 / upstreamResponseMs`，只在两者为正时计算。
输出 Token 保留上游用量口径，OpenAI 的输出已包含推理 Token，不重复相加或扣除。
该值表示上游响应创建到完成期间的平均输出速率，按官方时间戳精度计算，
不表示模型内部的纯解码速度，也不用于替代网关观测的首个输出等待与请求总耗时

请求列表优先展示上游平均速率。缺少有效上游耗时时，使用 `outputTokens × 1000 / latencyMs`
展示带 `≈` 的本地平均速率，并注明包含等待、重试和网络耗时；输出 Token 或耗时无效时显示缺失。
本地估算不补写 `upstreamResponseMs`，性能聚合仍只统计上游平均速率，不混合两种计时口径

### 诊断与恢复关联

详情接口按 `id` 可读取成功、失败或未完成请求，普通详情与列表不传输原始时间线。
管理员通过 `GET /api/admin/diagnostics/export` 下载 ZIP 附件，必须且只能指定一个目标。关联请求和补充错误沿用目标的查询范围

- `requestId` 按[管理端用量范围](#用量查询范围)查请求
- `errorId` 按[运维错误列表](#运维错误详情)的范围导出，可包含没有关联请求的系统事件

两种入口的尝试、重试与恢复关联都限于内置平台

响应类型为 `application/zip`，设置 `Content-Disposition: attachment` 与 `Cache-Control: private, no-store`。
包内 `diagnostics.json` 保存完整结构化证据，`summary.txt` 汇总请求结果、模型、时延、用量与缺口，
`README.txt` 说明证据边界；三个文件均来自服务端脱敏后的文档

#### 插件调用与宿主选号

`GET /api/admin/usage/records/detail?id=...` 仅在有已记录的插件调用时返回 `pluginTrace`，沿用[管理端用量范围](#用量查询范围)。旧记录可缺省此字段。请求列表及 Key 自助接口不返回该投影

`entries[]` 按记录顺序排列，`sequence` 为原事件序号，`elapsedMs` 为记录时距诊断开始的毫秒数，`attemptIndex` 对应 `attempts[]` 的尝试序号，0 表示请求级。`truncated=true` 表示诊断曾丢弃事件，缺失的调用、决定和流终态不作推断

| `kind` | 已记录的事实 |
| --- | --- |
| `call` | 宿主调用 ID `spanId`、`pluginId`、`instanceId`、`version`、`generation`、SDK 阶段 `stage` 和首结果 `outcome`（`ok`、`streaming`、`cancelled` 或固定故障码） |
| `selection` | 选号策略 `strategy`、候选数 `candidateCount`、本轮候选选择 `selectedAccountId`、该候选的 `smartScore` 与优先账号处理结果 `preferredResult`。选择候选不保证取得租约 |
| `selected` | 宿主为本次尝试记录的 `accountId`、`provider`、`transport` 与选号等待 `selectionMs`。无账号端点的账号和选号等待均为空。发送和交付结果见 `attempts[]` |

调用的 `durationUs` 为开始至首结果或调用结束的墙钟微秒数，不代表 CPU 用时。`queueUs` 为首次执行准入等待，`callbacks` 为回调次数，`callbackUs` 按回调时间并集计，`nextUs` 是其中等待 `next` 的部分。各项不可相加。`requestBytes` 和 `responseBytes` 仅统计提交到 RPC 队列的请求二进制段和首结果二进制段，不含 JSON、帧头及回调流量

- 路由、调度和重试调用可带 `policy.decision`，取值为 `unhandled`、`route`、`reject`、`pick`、`delegate`、`stop`、`retry` 或 `invalid`。可选的 `excluded`、`delayed`、`scored` 分别为排除、延后和评分数量
- 请求和尝试中间件的 `middleware` 记录正文处置，`pass_through` 为透传、`map_stream` 为转换下游流、`respond` 为自定义流、`empty` 为空响应。出站准备完成记作 `prepared`，响应校验失败记作 `invalid`
- 流式调用的 `stream` 来自该调用已记录的流终态，`outcome` 表示流终态，`durationUs` 从首结果计至流结束，`responseBytes` 只计消费者已取得的完整流事件字节。未记录终态时省略

#### 诊断包与事件

诊断包 `schemaVersion: 5` 用于故障分析，不是备份或导入格式。后端按目标 ID 收集请求、尝试、
完整已存时间线、错误原因链、原始上游错误及恢复关联；前端只负责下载。
`requests[].evidence` 保存详情、`trace`、`relatedRequests`、事发配置版本和尝试原因；
`requests[].errors` 保存同一请求的错误记录，`error` 保存按事件 ID 选中的错误，该事件不在请求内重复导出。
`environment.scope = export_time` 明确版本、构建与部署信息是导出时状态，不能代替事发环境

`request.routed.data.accountPolicy` 保存执行时冻结的账号策略与预算。
OpenAI 账号队满或超时后的重选记录为 `account.queue.reselect`；绑定迁移成功后，
`account.binding.migrated` 保存拒绝原因 `reason`、原账号 `fromAccountId` 和新账号 `toAccountId`。
首次认领、临时分流和失败重选不记录为绑定迁移

`attempt.failed.data.recovery` 保存 Provider 的重放安全性和恢复意图；`retry.decided` 保存当时
实际参与决策的门槛、剩余预算和发送状态，`retry.policy` 保存宿主及插件策略的停止事实。
已有的 `provider.precommit.released` 数据保留释放原因、预取字节数与等待时间，不等同于下游已提交

诊断快照中每次插件调用对应一条 `plugin.call`。已记录的 `plugin.decision` 与 `plugin.stream` 位于该条目的 `phases[]`，各自保留 `sequence`、`elapsedMs`、`stage` 和 `data`，沿用首事件的调用 ID、尝试和交换边界。跨调用还原顺序时按各阶段的 `sequence` 排列。`count` 含首事件和后续阶段，`lastSequence` 与 `lastElapsedMs` 指向最近阶段。各阶段均占事件数及字节预算，随首事件一起淘汰

Trace v3 为路由、账号选择、失败、重试、响应边界及终态事实预留独立的 64 KiB 预算，
普通事件另有 64 KiB 预算，总事件数最多 128。包含元数据的完整 JSON 快照最多 128 KiB，
生成与解压共用同一上限。完整编码超限时先淘汰普通事件，再淘汰关键证据。
`stageCounts` 记录至多 64 类已采集阶段的次数，
事件淘汰不抹除阶段计数。`droppedEvidenceEvents` 与 `stageCountOverflow` 分别报告关键证据淘汰和阶段统计超限

迁移 0070 删除升级前的诊断快照，原记录的用量和费用仍可查询。涉及旧记录的续写回放可能缺少关联证据

请求正文事件 `client.request.body` 和 `upstream.request.body` 只记录该阶段的字节数 `body.bytes`。
入站和出站可能经过协议改写或压缩，长度不同不能直接说明内容丢失

OpenAI Responses 的 `provider.request.input` 记录 Provider 收到的输入统计，
`provider.request.outbound` 记录原生出站前的统计和 `hasPreviousResponse`。
出站插件接管时，`provider.request.native` 只反映插件改写前的状态。准备发送不等于已确认发送

- `tools` 为工具定义数量。`input.items` 为当前输入项总数，`input.messages` 统计 `type=message` 或无类型且带 `role` 的消息
- `input.reasoningItems` 统计当前输入数组中 `type=reasoning` 的项数，`input.firstReasoningIndex` 是首个推理项从 0 开始的下标，无匹配时为 `null`
- `tools` 或 `input` 缺失或不是数组时，对应计数为 `null`。增量请求只统计本次发送的输入，不能据此判断完整历史

请求诊断不计算正文、指令、工具定义或历史输入的内容指纹。出站缓存键和关联头以摘要记录，
`provider.request.account_scope` 保存账号归属依据及处理前后的关联标识摘要。
有轮次标识时，`trace.turnHash` 保存按客户端 Key 隔离的轮次摘要

`provider.response.usage` 从已解析的上游终态单独提取已知数值字段，区分缺失、无效和明确的零，
同时保存共享 parser 的解析结果；`request.usage` 保存最终提交持久化前的网关归集值。
`provider.response.parse_gap` 标记 JSON 或 canonical 投影失败，原始 wire 继续透传。
上述关键事实随请求终态保存；未采集的事实无法由导出补回

`provider.response.usage` 的 `inputTransformations.state` 描述上游终态的 `response.input_transformations`。
`missing` 表示未提供，`invalid` 表示值不是数组（含 `null`），`empty` 和 `non_empty` 分别表示空数组和非空数组。
仅数组提供 `reasoningRemoved` 和 `byReason`，分别统计 `type=reasoning` 且 `action=removed` 的总数和各原因次数。
原因只保留 `organization_mismatch`、`end_user_mismatch`、`model_mismatch`、`prefix_mismatch` 和 `turn_boundary`，
其余及缺失原因归入 `other`。非空数组也可能没有推理项移除记录。移除报告本身无法确定缓存未命中的原因

#### 脱敏与导出限制

采集阶段仍按有界 trace 合同处理未知 JSON 键和值，未知事件名称保留摘要；导出不会补造被省略的原文。
下载端按 Provider 凭据、管理认证与传输头合同移除令牌、密钥、认证头、Cookie 和 URL 认证部分，
移除账号联系信息及客户端 IP，保留关联 ID、错误 code/message、套餐、状态和重试事实。
OAuth 字段依据 CPR 导出结构及官方 Codex `TokenData`，不按 `token / secret / credential` 等泛称删除业务字段。
原始错误中可解析的嵌套 JSON 展开后脱敏；任意业务内容不属于凭据识别范围

收集共享 20 秒预算，最多包含 8 个关联请求和 128 条错误记录，优先保留主请求的最终错误。
导出另有文本、节点与深度预算，正文截断仍保留格式版本、目标和缺口；超限会写入 `exportTruncated`、`redaction.truncatedValues` 和缺口记录。
`availability.gaps` 明示未记录、淘汰、截断、读取失败及记录中缺失的决策事实，`omitted` 说明主动省略范围。
异步观测尚未落盘、已过期记录、未采集的请求正文与上游内部状态无法由导出补回，`null` 不表示没有发生错误

#### 自动恢复关联

错误记录中的“后续已恢复”表示系统关联到了同一 Key 和会话的后续成功请求。后续请求须在原请求结束后 30 秒内开始

- 网关要求重放完整历史时，非预热的新链请求只关联唯一匹配的待恢复续接。双方的轮次摘要须相同或都缺失。
  每次关联更新重放尝试次数，成功后记录恢复请求
- OpenAI HTTP/SSE 请求成功后，关联同一 Provider 下所有符合条件的待恢复 WebSocket 失败。原请求须因上游不可用而失败、上游发送状态不明且尚未向下游交付

原请求保留“失败”或“未完成”终态及已采集的上游错误。
`upstreamSendState = ambiguous` 表示无法确认该次上游执行结果，不代表后续恢复请求失败；
恢复关联也不等于逐字节验证过两次请求正文

#### WebSocket 历史重放诊断

在续写失败或恢复成功的请求上调用 `GET /api/admin/usage/records/detail?id=...`，
可通过 `replay` 查看重放诊断。没有关联的重放尝试时返回 `null`。
诊断包中的 `requests[].evidence.detail.replay` 使用相同结构

| 字段 | 含义 |
| --- | --- |
| `failure`、`reason`、`recovery` | 续写失败请求、重放原因、后续成功请求。尚未成功时 `recovery` 为空 |
| `verified` | 能否按轮次摘要、尝试次数和顺序确认首次重放。无法确认时，已有的恢复请求仅供跳转排查 |
| `before`、`first`、`next` | 失败续写引用的父请求、首次重放、恢复成功后的直接续写。首次重放可能失败，无法唯一确定的样本为空 |
| `accountChanged` | 续写失败时的账号与成功恢复账号是否不同。失败请求没有账号时使用已确认的父请求账号 |
| `cacheKeyEqual` | 父请求和首次重放的出站 `prompt_cache_key` 是否相同。两边都未设置时无法比较 |
| `history` | 已核对的前缀一致时为 `equal`。按顺序检查指令、工具定义和历史输入，首个变化返回 `instructions`、`tools`、`message`、`tool_result` 或无法细分的 `input` |

每个请求样本包含 `id`、`logicalOutcome`、`inputTokens`、`cachedInputTokens` 和 `uncachedInputTokens`。
未缓存输入等于输入减去缓存输入。缺少任一数值或缓存输入大于输入时返回 `null`，明确的零保留

每次查找在同一客户端 Key 下按时间方向最多检查 256 条请求，再核对会话和轮次或响应标识。
父子关系由 `previous_response_id` 与客户端收到的响应 ID 确认。多条续写引用同一恢复响应时，`next` 为空。
缓存键和历史前缀只比较同一 Provider 下已确认发送的最终尝试。Provider 不支持比较时两项均为 `null`。
新采集的请求只保留输入统计，`history` 返回 `null`。已有记录仅在双方都保留足够的历史指纹且均为全量请求时可比较。
详情只返回比较结果，前缀和缓存键一致也不能证明上游缓存命中

### 费用与服务档位

独立 Provider 按端点或模型声明的[价目](../backend/crates/gateway-plugin/sdk/docs/providers.md#计价)结算。按 Token 计价时根据用量计算，不叠加插件上报金额。由插件定价时，完成请求须上报美元总额，免费操作显式上报 `0`。无价目也无上报金额时费用未知。有金额限额的 Key 缺少价目时拒绝执行

内置 Provider 的本地费用估算按实际发送给上游的请求模型（`upstreamModel`）查价，结合响应中的实际
用量计算；客户端请求 A、路由后发送 B 时按 B 计价，响应返回 C 不改变计价模型。实际发送模型缺少
定价时不估算，也不借用响应模型的价格。Provider 明确上报的已计费金额仍优先于本地估算

xAI 的 `cost_in_usd_ticks=0` 表示上游没有报告费用，不证明请求免费；正数才作为上游账单。
未报告时，只有已知价格且能覆盖本次费用的请求才使用本地估算，未知价格或无法覆盖的托管工具费用保持未知。
动态 latest 与 beta/internal 别名不借用具体型号的内置价格；显式配置的模型价格仍可用于估算

OpenAI Responses 的 `serviceTier` 与本地估价取最终出站 `service_tier`。回显不覆盖或补缺。发送 `priority`、回显 `default` 时仍按 Priority 估价

| 出站档位 | 展示 |
| --- | --- |
| `priority`、`fast` | `Fast` |
| `flex` | `Flex` |
| `default`、`standard` 或缺失 | `Standard`，缺失时不补写 `serviceTier` |
| 其他非空值 | 首字母大写 |

- 按模型、档位及上下文区间查登记价。缺价不估算（含 `auto` 及未知档位）。倍率为所选档与标准档的费用比，托管工具费不随 Token 档位倍增
- `requestedServiceTier`、`upstreamServiceTier` 分存于 Provider metadata，客户端 `response.service_tier` 不改。Fast 不证明实际加速，估价不替代账单。记录生成后查询不回填或重算

本地计价使用[模型定价](#模型定价)的生效规则。缺少内置、同步及人工价格时不生成估价。本地
费用明细、有效单价、服务档位与自定义倍率随终态记录持久化，后续改价和清除覆盖不重算历史明细。
记录没有费用快照时，按内置规则核对总额后补充拆分，核对失败只显示原总额。
管理端、概览与 Key 用量共用 `billing.multiplierDisplay`。只有总额时为 `null`，有明细时形如 `{ "tier": "1.00x", "custom": "1.2345x" }`。无额外倍率时 `custom` 为 `null`。服务端确定精度，界面翻译档位与自定义倍率标签

`billing.longContextBillingApplied` 表示已应用长上下文价格区间，与服务档位、自定义倍率独立；
费用快照未记录该事实或只有总额时返回 `false`，不按当前价格倒推历史标识。图像明细通过可选的
`billing.image` 返回 `inputAmountDisplay`、`cacheReadAmountDisplay`、`inputPriceDisplay` 和
`cacheReadPriceDisplay`；存在该字段时，普通输入与缓存字段仅表示文本输入，输出字段表示图像输出

## 11. 版本、更新与重启

| 方法 | 路由 | 主要 query/body | 说明 |
| --- | --- | --- | --- |
| `GET` | `/api/admin/system/version` | 无 | 当前构建、部署模式及进程内的运行通道摘要 |
| `POST` | `/api/admin/system/relay/probe` | `{ targetInstanceId }` | [从本机探测另一台 Gateway](#中继探测) |
| `GET` | `/api/admin/system/logging` | 无 | 当前实例的文件日志队列与写盘指标 |
| `GET` | `/api/admin/system/update/detail` | `refresh?`、`summaryOnly?`、`channel?` | 按临时通道读取或刷新 Release 详情 |
| `GET` | `/api/admin/system/update/events` | 无 | SSE 更新事件流 |
| `POST` | `/api/admin/system/update` | `{ targetVersion, channel? }` | 受理后台在线更新，返回 `202` |
| `GET` | `/api/admin/system/update/status` | 无 | 查询当前更新或回滚状态 |
| `POST` | `/api/admin/system/rollback` | 无 | 回滚到保留的上一版本 |
| `GET` | `/api/admin/system/restart/check` | 无 | 只读检查重启目标与启用插件 |
| `POST` | `/api/admin/system/restart` | `{ confirmation? }` | 复核兼容性风险确认并重启，保留插件启用配置 |

- **版本**　只查本机构建和通道缓存。未就绪返回 `updateCached=false`、`latestVersion=null`。`updateChannel` 由运行版本推导，取 `stable`、`alpha`、`beta`、`rc`、`exp` 或 `unknown`
- **重启**　`restartSupported` 独立于更新。`instanceId` 每次启动随机生成，进程内不变。重启后须确认 ID 已变且版本符合目标
- **集群**　`deploymentMode="cluster"`、`restartSupported=false`。更新、回滚、重启及预检均返回 `409`，由部署方[统一操作](../deploy/cluster.md#变更和扩缩容)

### 中继探测

管理员在集群 Gateway 上调用 `POST /api/admin/system/relay/probe`。只接受目标实例的 `instanceId`，从目标的版本接口获取。传入本机 ID 或无效 UUID 返回 `400`，额外字段返回 `422`。单机返回 `409`，同一来源已有手动探测在途时返回 `429`

探测完成返回 `200`。检查 `success` 判断是否通过，`sourceInstanceId`、`targetInstanceId` 标明方向，`elapsedMs` 为本机耗时，含目录查询。成功时 `failure=null`，失败时按下表排查

| `failure` | 含义 |
| --- | --- |
| `draining` | 发起端正在排空 |
| `source_unavailable`、`target_unavailable` | 无法取得来源或目标登记，或来源登记与本机通告地址不符。检查心跳及 Redis |
| `connect`、`tls` | 建立 TCP 连接或原生双向 TLS 握手失败 |
| `exchange`、`mismatch` | 无法完成探测帧收发，或应答内容与预期不符 |
| `timeout` | 本次探测超过 2 秒 |

一次请求仅验证一个方向。部署验收见[按需检查中继](../deploy/cluster.md#按需检查中继)

### 文件日志指标

管理员读取 `GET /api/admin/system/logging`。响应数组每项对应一个启用的文件通道，无文件输出时为空。
仅返回当前进程的即时采样和启动以来的累计值，重启后重新计数。各计数器独立采样，并发写入期间可能有瞬时差异

| 字段 | 含义 |
| --- | --- |
| `channel` | `application`、`oauth-recovery` 或 `request-dump` |
| `regular`、`reserve` | 普通额度和 WARN / ERROR 预留。各含当前 `items`、`bytes`，峰值 `peakItems`、`peakBytes`，上限 `limitItems`、`limitBytes`。额度包含写入中的记录和队列命令开销 |
| `rejectedItems`、`rejectedBytes`、`rejectedClosed` | 分别因条数上限、字节上限和接收端关闭而拒收的**记录条数**。预留接收成功不计拒收，预留也不足时按最后一次失败原因计一次 |
| `rotation`、`sync` | 写线程轮转与原始分片磁盘同步的调用次数 `count`、最近耗时 `lastMicros` 和最大耗时 `maxMicros`，单位微秒。包含失败的调用。轮转计入写线程等待时间，同步包含正常退出时的活动卷，排除 gzip 文件同步 |
| `syncFailures` | 原始分片磁盘同步失败次数 |

### 更新通道与版本检查

详情与安装接口的 `channel` 只对本次操作有效，省略时取运行通道。响应的 `policy` 包含 `channel` 和 `availableChannels`。普通实例可选 `stable`、`rc`、`beta`、`alpha`，实验实例仅可选 `exp`。
未知枚举值返回参数错误。禁用通道、跨实验线、跨大版本、降级或同版本重装返回 `409`。安装时同时提交已确认的 `channel` 和 `targetVersion`，服务端按[升级规则](../deploy/README.md#版本命名与升级规则)复核目标

| 详情查询结果 | `hasUpdate` | `latestVersion` | `releaseUrl`、`notes` |
| --- | --- | --- | --- |
| 通道发布了可安装的更高版本 | `true` | 通道发布版本 | 该版本的 Release 信息 |
| 通道版本等于或低于当前版本 | `false` | 通道发布版本 | 该版本的 Release 信息，运行版本缺少公开说明时为空 |
| 构建或部署配置不支持在线更新 | `false` | `null` | 为空，通过 `unsupportedReason` 返回原因 |
| 发布信息检查失败 | `false` | `null` | 为空，通过 `warning` 返回原因 |

`summaryOnly=true` 优先于 `refresh`，按发布索引检查版本，仅对更高候选核对公开 Release 和当前平台附件；`notes`、`releaseUrl` 为空。`updateSupported` 表示当前构建和部署配置是否支持在线更新，远端检查失败时仍保留此能力。GitHub 限流时，`retryAt` 为最早可重试的 RFC 3339 时间，`retryAtDisplay` 按部署时区展示；其他情况两者均为 `null`。
普通查询缓存 20 分钟，手动刷新最短间隔为 60 秒；临时错误缓存 60 秒，限流按来源退避。
目标变化须重新检查并确认。下载与校验见[在线更新](../deploy/README.md#管理端在线更新)

### 安装与进度查询

更新 POST 在本地校验目标版本、保存任务后返回 `202`，含 `operationId`、`targetVersion`、`deploymentMode` 和 `message`。后台负责复核 Release、下载、校验及替换文件。
安装任务在 `preflight` 步骤执行[数据库只读检查](../backend/migrations/README.md#在线升级预检)。未通过时任务以 `failed` 结束，保留已安装文件与已有备份。命中可修复差异时，进度会按执行顺序列出所有命中的迁移编号，实际修复由目标程序启动时执行。
通过 SSE 的 `operationId` 跟踪进度，或查询 `/update/status` 的 `operation`。`status` 取 `idle`、`running`、`succeeded` 或 `failed`。终态含 `finishedAt`，失败原因在 `error`，状态落盘后发送终态事件。
断开连接不取消任务。响应丢失时先查询状态，重新打开更新页面可查看最近任务。
更新和回滚均校验发行身份，在文件交换前后复核全局配置版本。失败或取消时成组恢复二进制、Web 和官方插件目录。插件兼容风险在重启前确认

### 重启前检查与确认

客户端重启前调用 `restart/check`，返回 `targetVersion`、`releaseManifestSha256`、`configRevision` 和 `incompatiblePlugins`，
每项包含 `instanceId`、`name`、`reason`，检查不修改插件状态。源码运行的目标版本与发行摘要为空，检查当前宿主兼容性。
存在不兼容插件时，客户端展示列表并取得确认后，将完整检查结果作为 `confirmation` 提交重启请求。
服务端在重启锁内重新检查，目标或配置变化返回 `409`，须重新检查并确认。确认后保留启用配置，重启时不兼容实例保持未启动，不挂载能力或故障占位；插件额外认证和拦截停止生效，宿主原生认证继续执行。
没有兼容性风险时可省略确认，不切换插件版本、接受其他制品或改写配置版本

重启受理后，旧服务拒绝更新、回滚和重复重启，返回 `409`；客户端等待新进程就绪后重新连接

### 安装状态与回滚判断

状态响应的 `currentVersion` 表示已安装文件的版本，运行中的版本仍以 `/version` 为准。
`needRestart=true` 表示已验证的安装文件尚未在当前进程生效，此时应调用重启接口，不能重复发起更新或切换通道。
`operation` 表示最近一次操作的状态。用 `hasUpdate` 判断远端是否有可安装版本。
手动部署后按实际文件校准 `currentVersion`；无法核实的回滚备份不返回 `previousVersion`。
运行期间的外部文件变动或不完整安装返回错误，不伪装成安装成功。
Host 关闭或任务取消会记录失败终态；状态查询会收敛无执行锁的遗留 `running`。
异常退出留下的锁仍遵循 30 分钟过期规则，未过期前不会抢占其他进程的操作。
升级准备与手动部署见[镜像升级与源码构建](../deploy/README.md#镜像升级与源码构建)

## 12. 插件管理

[安装与来源](#安装包与来源) · [图标](#图标读取) · [运行实例](#121-运行实例) · [切换版本](#版本切换与私有状态) · [绑定范围](#能力绑定与范围) · [发布状态](#发布状态) · [管理扩展](#122-管理扩展页面与原始-api)

除公开入口外均需管理身份。图标与[管理扩展](#122-管理扩展页面与原始-api)标明的原始接口直接返回资源、插件或模型响应，其余遵循[管理响应约定](#管理响应与错误)

[首次安装](plugins.md)按摘要确认完整信任，尝试创建默认配置。兼容且配置完整时启用，缺必填项时待配置。开发见 [SDK](../backend/crates/gateway-plugin/sdk/README.md)

[用量服务](../backend/crates/gateway-plugin/sdk/docs/usage-data.md)可查询和维护明细、聚合及试算费用。声明 Provider 能力的插件默认查询当前实例，其他插件默认查询全平台。插件可显式指定范围。聚合贡献按已有维度计入总量与趋势，不新增明细

### 安装包与来源

| 方法 | 路径 | 行为 |
| --- | --- | --- |
| GET | `/api/admin/plugins/catalog` | 按插件搜索、筛选和分页，返回当前页摘要与本地版本数 |
| GET | `/api/admin/plugins/catalog/{pluginId}` | 查询单个插件的配置及关联制品，未安装时响应为 `null` |
| GET | `/api/admin/plugins/artifacts` | 可用 `pluginId` 限定单个插件，省略时返回全部制品。列出制品的 `metadata`、固定 `source`、`installedAt` 与可为 `null` 的 `acceptedAt` |
| GET | `/api/admin/plugins/artifacts/{sha256}/icon?theme=light\|dark` | 管理身份；按不可变制品摘要读取已校验图标；无图标返回 404 |
| POST | `/api/admin/plugins/artifacts/upload` | 上传原始 tar.gz 包体，最多 32 MiB；查询参数 `sha256` 必须固定已解析的包；确认信任并完成安装 |
| POST | `/api/admin/plugins/artifacts/upload/verify` | 同样接收原始包体，只读解析并校验，返回 `metadata` 与 `source`，不安装 |
| POST | `/api/admin/plugins/artifacts/install` | 从 URL 或固定 GitHub Release 下载、校验，确认信任并完成安装 |
| POST | `/api/admin/plugins/artifacts/verify` | 按远程来源只读解析并校验完整包，返回 `metadata` 与固定 `source`，不持久化或启动插件 |
| POST | `/api/admin/plugins/artifacts/accept` | 严格请求 `{ "sha256": "<小写 SHA-256>" }`，确认信任已导入制品并完成安装 |
| POST | `/api/admin/plugins/artifacts/delete` | 请求 `{ "sha256": "<小写 SHA-256>" }`，删除未被引用的制品 |
| POST | `/api/admin/plugins/uninstall` | 请求 `{ pluginId, instances: [{ id, revision, artifactSha256 }], artifacts: [sha256] }`。成功返回 204。仅支持可卸载的非内置插件。核对全部实例、在途调用及已安装版本后分步停用、删除。范围或版本变化返回 409，失败时先刷新，再确认剩余步骤 |
| POST | `/api/admin/plugins/releases/query` | 查询指定 GitHub 仓库的最新稳定版或明确 tag |
| POST | `/api/admin/plugins/updates/check` | 按插件已保存的来源和策略查询 Release，只读，不下载或切换实例 |
| GET / POST | `/api/admin/plugins/source-credentials` | 列出公开授权范围，或创建独立下载凭据 |
| POST | `/api/admin/plugins/source-credentials/delete` | 请求 `{ "id": "<凭据 ID>" }`，删除未被来源引用的下载凭据 |
| GET / POST | `/api/admin/plugins/update-sources` | 查询或显式改变插件后续安装的允许来源及更新检查策略 |

删除制品时，同一事务会清理该制品使用过且已无任何制品引用的下载凭据；删除插件的最后一个版本时，
同时清理其来源规则、更新检查策略及出站代理引用。其他版本共享的凭据、代理本身和审计记录保留，
独立创建但未被该制品使用的下载凭据不会被顺带删除。完整卸载后重新安装不受旧来源规则限制

#### 插件目录与版本

`GET /api/admin/plugins/catalog` 的 `page` 从 1 开始，`pageSize` 默认为 20，范围为 1 至 200。
`search` 忽略大小写匹配插件 ID、显示名称、发布者或描述。`status` 可选 `unaccepted`、`unconfigured`、
`enabled`、`disabled`、`pending`、`failed`、`incompatible` 或 `unknown`。省略筛选参数时包含所有状态

返回 `items`、`page`、`configRevision` 和 `pendingCount`。按最近安装时间降序排列，同一时间按插件 ID 升序。
`page.total` 统计筛选后的插件数。每项的 `versionCount` 统计该插件在本地保存的制品，包括尚未确认信任的包。
列表和版本数查询不访问远端仓库

每项包含 `pluginId`、`displayName`、`publisher`、`description`、`version`、`sha256`、`icon`、`contributes`、
`versionCount`、`status`、`multipleEnabled` 与当前实例摘要 `current`。优先选择已启用实例，再按实例修订号降序、
实例 ID 升序选择。无配置时 `current` 为 `null`，展示最近安装的制品

单插件详情的 `configurations` 按上述优先级排列，首项为当前实例。`artifacts` 仅包含这些实例引用的制品，
无配置时包含最近安装的制品与最近安装且已确认信任的制品，按安装时间降序返回。
`versionCount` 和 `hasBuiltin` 覆盖该插件全部本地制品。完整版本记录通过 `GET /api/admin/plugins/artifacts?pluginId=...` 读取

#### 包信息

安装包使用的版本与字段规则见 [SDK 清单](../backend/crates/gateway-plugin/sdk/docs/manifest.md)。
插件 ID 由 `publisher + "." + name` 派生；`displayName` 和可选 `author` 仅用于展示

制品 `metadata` 返回 `pluginId`、`name`、`displayName`、`publisher`、可为 `null` 的 `author`、`version`、
`description`、`license`、`sha256`、`platforms`、可为 `null` 的 `icon`、`contributes`、
`configurationSchema`、`secretFields` 和 `stateNamespaces`。`contributes` 是以稳定 snake_case capability 为 key 的对象；每个值包含
`id`、`version`、`stages`、`inputFormats` 和 `outputFormats`。中间件还可返回 `httpPaths`、`omitBodyAt` 和 `websocketErrorCodes`，分别列出 HTTP 路径规则、省略请求正文的阶段和订阅的原生 Responses WebSocket 下行错误码。这些字段为空时省略，见 [SDK 清单](../backend/crates/gateway-plugin/sdk/docs/manifest.md#扩展项简写)。
`id` 是实例绑定引用的完整贡献项 ID，客户端必须通过
当前制品的 `contributes` 映射确定其 capability，不能解析 ID 文本推测能力

#### 图标读取

`metadata.icon` 为清单中的包内路径或 `{ "light": "...", "dark": "..." }` 对象；未声明时为 `null`。
配置示例、支持格式与文件限制见 [SDK 插件图标](../backend/crates/gateway-plugin/sdk/docs/manifest.md#插件图标)

读取浅色主题图标使用 `GET /api/admin/plugins/artifacts/{sha256}/icon?theme=light`：

- `sha256` 为制品的 64 位小写十六进制摘要；`theme` 必填，值为 `light` 或 `dark`。单路径图标在两种主题下返回相同内容
- 成功返回图片原始字节，`Content-Type` 为清单声明的 MIME，保留原图片格式。制品不存在或未提供图标时返回 `404`
- 响应包含 `X-Content-Type-Options: nosniff` 和 `Cache-Control: private, max-age=31536000, immutable`；缓存按制品摘要与主题区分
- SVG 使用 sandbox CSP 隔离，允许内联样式和 data 图片，禁止脚本执行与外部资源请求

客户端应将接口地址用于 `<img src="…">`，不内联 SVG，也不把清单路径拼成文件系统路径或公开 URL。
没有图标时由客户端显示通用图标

#### 解析与确认安装

本地包先调用 `artifacts/upload/verify`，远程包先调用 `artifacts/verify`。校验只返回包信息与来源，
不保存、不确认信任、不启动插件，也不代表实例配置或私有状态已经兼容。
修改文件、地址、Release、摘要、凭据或代理选择后必须重新校验；确认安装时固定校验返回的身份、版本与摘要

远程解析请求包含 `location`、可选 `credentialIds` 和 `outboundProxyId`，不需要预先提供 ID 或版本。
更新已有插件时可传 `expectedPluginId` 锁定预期身份；首次安装从包内清单读取身份，并按该身份复核已保存的来源绑定。
URL 与 GitHub 的 `location.sha256` 在解析时均可省略，由服务端计算实际包摘要；提供摘要时必须通过匹配检查

确认安装时，将解析返回的 `metadata.pluginId`、`metadata.version` 和 `metadata.sha256` 分别填入
`pluginId`、`version`、`location.sha256`，与预检时的来源、凭据和代理选择一起提交 `artifacts/install`。
这三个字段在远程安装时必填，确保实际安装内容与确认的包相同。清单身份、版本、平台、摘要和包结构
必须通过校验；宿主范围与能力版本的兼容提醒见[创建与更新](#创建与更新)。
来源类型、地址或代理选择变化返回冲突，需要先显式修改更新来源。相同包及来源重复安装为幂等操作；
同一插件版本的平台产物不允许替换成不同内容。安装新版本时保留其他已安装版本

```json
{
  "pluginId": "acme.example",
  "version": "1.0.0",
  "credentialIds": [],
  "outboundProxyId": null,
  "location": {
    "kind": "url",
    "url": "https://downloads.example.org/plugin.tar.gz",
    "sha256": "<64 位小写十六进制摘要>"
  }
}
```

上传、远程安装和 `artifacts/accept` 成功响应均为平铺对象：

```json
{
  "artifact": {
    "metadata": {},
    "source": { "kind": "upload" },
    "installedAt": "2026-09-22T00:00:00Z",
    "acceptedAt": "2026-09-22T00:00:01Z"
  },
  "configRevision": 2,
  "defaultInstanceId": "<实例 UUID 或 null>",
  "configurationRequired": false
}
```

接受制品前拒绝非法 schema 和外部引用。已有实例时跳过默认配置的生成与校验，不创建或切换实例，`defaultInstanceId=null`。同一摘要可重试，不产生副本

**接受时若无实例**，用稳定的 creation ID 创建默认实例

1. **命名**　展示名去除两端空白后超过 128 字节时改用插件 ID
2. **配置**　仅普通字段取 schema 默认值。对象已存在、必填或自带对象默认值时才补子字段。类型错误或普通配置含敏感字段则校验失败
3. **绑定**　按[能力绑定规则](#能力绑定与范围)为适用贡献项及阶段创建空范围默认 binding
4. **启用**　配置完整且版本兼容时启用。缺必填项则停用并返回 `configurationRequired=true`。宿主范围或能力版本不符时停用，等待手动确认

宿主发行目录导入的制品只写入不可变包和来源，`acceptedAt=null`；确认来源与版本后调用 `artifacts/accept`。未接受制品不能用于创建、更新或启用实例

GitHub 的 `location` 使用 `kind: "github"`、`repository: "owner/repo"`、`tag`、`asset`、
`allow_prerelease` 和 `sha256`。解析时优先使用显式摘要或 GitHub 的 SHA-256，缺失时读取同一 Release 的
`checksums.txt`；都未提供时计算下载内容的摘要供确认安装使用。显式摘要与 GitHub 摘要冲突时拒绝下载。
摘要用于内容一致性检查，不证明发布者身份，只应安装可信来源的插件

#### GitHub Release 查询

查询请求为 `{ "query": { "repository": "owner/repo", "tag": null, "allowPrerelease": false }, "credentialIds": [], "outboundProxyId": null }`。
`tag: null` 查询最新稳定版；预发行版须指定 tag 并允许预发行。响应包含固定 tag、产物列表、`queriedAt`
和 `expiresAt`。显式查询刷新成功结果，同一批并发查询共享结果；下载固定 tag 的产物可复用 1 小时内的元数据，失败缓存 30 秒；限流返回错误，不转换成空列表

#### 下载认证与代理

下载凭据创建字段为 `name`、`origin`、`pathPrefix`、`purposes`、`authentication`。
`purposes` 可选 `metadata`、`artifact`；`authentication.kind` 可选 `github`、`bearer`、`basic`、`header`，
分别携带 `token`、`token`、`username/password`、`name/value`。列表与创建响应只返回 ID 和授权范围。
每次重定向都按 origin、路径段边界和用途重新匹配凭据，重叠授权拒绝执行。
来源 URL 使用 HTTPS，不包含用户信息、查询参数或片段；回环地址允许 HTTP，供本机来源使用

查询、校验和远程安装的 `outboundProxyId` 指向已保存的出站代理，与下载凭据独立，公开来源也可选择代理。
省略或 `null` 表示使用部署默认出口；代理失败不会回退直连。查询与下载期间代理配置变化时返回 `409`，需重新操作。
查询缓存与限流按凭据及代理身份隔离。制品历史 `source.outbound_proxy` 只保存下载时的 `{ id, revision }`，不返回代理地址或认证信息。
仍被更新来源或制品引用的代理不能删除；修改后续来源不会清除已安装制品的历史引用

#### 更新来源与检查

修改更新来源请求为 `{ "pluginId": "acme.example", "source": { "kind": "github", "repository": "owner/repo" }, "policy": { "kind": "stable" }, "outboundProxyId": null }`；
其他可选来源为 `upload` 或带 `url` 的 `url`。`policy` 省略时为 `manual`；GitHub 还支持 `stable`（最新稳定版）和
`{ "kind": "pinned", "tag": "v2.0.0-rc.1", "allow_prerelease": true }`。其他来源只支持 `manual`。
来源、策略和代理选择一同持久化与审计；代理字段省略或 `null` 保存为部署默认出口。`upload` 和 `builtin` 不接受代理。
变更不改变已安装包的历史来源，不自动下载、接受制品或切换实例版本

检查更新请求为 `{ "pluginId": "acme.example", "credentialIds": [] }`，返回 `binding` 和 `release`。
服务端使用已保存的来源、策略和代理，不接受临时替换仓库或代理；查询期间来源变更返回 `409`，不可访问或限流仍返回错误。
`release` 仅是来源元数据，不表示插件包已完成身份、版本、平台和摘要校验或兼容风险检查；选择产物后仍须显式调用安装接口，
安装成功也不会自动修改现有实例的固定制品。手动策略和不支持 Release 查询的来源返回明确错误，不伪装为没有更新

### 12.1 运行实例

| 方法 | 路径 | 行为 |
| --- | --- | --- |
| GET | `/api/admin/plugins/instances/runtime` | 读取实例运行诊断，不返回配置、密钥或安装包元数据 |
| GET | `/api/admin/plugins/instances` | 列出实例配置、功能绑定、配置完整性及发布状态，不返回 secret 值 |
| POST | `/api/admin/plugins/instances` | 创建实例，返回 `id` 和 `configRevision` |
| POST | `/api/admin/plugins/instances/update` | 请求 `{ "id": "<实例 ID>", "instance": { ...配置字段 } }`，整体更新实例 |
| GET | `/api/admin/plugins/instances/version-plan?id=<实例 ID>&artifactSha256=<目标摘要>` | 只读生成版本设置草稿，不启动插件、不返回密钥值 |
| POST | `/api/admin/plugins/instances/switch-version` | 请求 `{ "id": "<实例 ID>", "target": { "artifactSha256": "<已安装目标摘要>", "expectedRevision": 1 } }`，准备后切换版本 |
| GET | `/api/admin/plugins/instances/rollback-plan?id=<实例 ID>` | 只读列出当前版本、实例 revision 与按语义版本降序排列的已安装、已接受且有配置快照的旧版候选，不启动插件 |
| POST | `/api/admin/plugins/instances/rollback` | 请求 `{ "id": "<实例 ID>", "target": { "artifactSha256": "<已安装且已接受旧版摘要>", "expectedRevision": 1 } }`，校验后回滚 |
| POST | `/api/admin/plugins/instances/disable` | 请求 `{ "id": "<实例 ID>" }`，停用实例并发布新集合 |
| POST | `/api/admin/plugins/instances/delete` | 请求 `{ "id": "<实例 ID>" }`，删除已停用实例 |

运行诊断返回 `configRevision`、可为 `null` 的 `publishedRevision`、`pendingCount` 和按实例 ID 索引的 `instances`。
每个值与实例的 `runtime` 字段相同。诊断与目录中的 `pendingCount` 均统计所有已启用且运行状态为
`awaiting_publication`、`preparing`、`draining` 或 `unknown` 的实例，不受目录筛选和分页影响

#### 创建与更新

创建与更新的配置字段为 `name`、`artifactSha256`、`enabled`、`configuration` 和必填的 `bindings`，
`secrets` 可选。输入严格拒绝未知字段。`artifactSha256` 必须指向
已接受的制品。`configuration` 是匹配插件 schema 的 JSON 对象；敏感字段必须
放入 `secrets`，按字段更新：字符串设置对应值，`null` 清除对应字段，未出现的字段保留。省略 `secrets` 或传空对象均不修改密钥
同版本编辑以当前值为基础；跨版本编辑优先以目标版本快照的密钥为基础，没有快照则使用当前值。创建以空集合为基础，密钥值不会返回给管理端

声明 `provider` 的制品还在 `metadata` 同级返回 `configurationDefaults`，仅包含可公开的 schema 默认值。创建新实例时以此为起点，不复制其他实例的地址、密钥或资源

启用、更换版本或回退时，目标版本须支持该实例所有账号使用的认证方式，包括停用账号。宿主只核对认证方式，不读取凭据正文来判断版本兼容性。校验失败时保留已发布的版本

创建可传 `creationId`（标准小写 UUID），同一草稿重试复用该 ID，已保存且内容不同则返回 409，不创建副本或覆盖旧配置。
相同内容的重试仍会重新准备并发布，不保证配置 revision 不变。更新可传 `expectedRevision`，与实例列表的 `revision`
不一致时返回 409，管理员应重新加载后确认。创建不能传 `expectedRevision`，更新不能传 `creationId`。
删除实例会一并删除其 secret、私有状态与版本配置快照，停用则保留这些数据

保存启用配置时，可传 `replaceInstances: [{ "id": "<旧配置 ID>", "expectedRevision": 1 }]`，
明确确认同时停用的同插件配置（最多 256 项，不得包含当前配置或重复 ID）。同一插件默认最多启用一个实例，省略且有互斥的启用配置时返回 409。
双方制品都声明 `provider` 且使用不同的有效 `configuration.provider_id` 时允许同时启用。已有实例独占平台名，显式停用也不转移所有权。
不能将已有实例切换成另一个插件。
目标配置准备通过后，停用旧配置与保存目标在同一事务提交，旧配置及其密钥、私有状态保留。
待停用配置必须仍启用且 revision 与确认时一致，否则返回 409，重新读取并确认后再提交

列表项包含 `id`、`name`、`artifactSha256`、`enabled`、`configurationRequired`、`configuration`、
`secretFields`、`bindings`、`revision`、`running`、`publishedRevision`、`runtime`、`compatibilityWarning`、`loadError` 和 `apiDeprecations`。
`compatibilityWarning` 表示宿主范围或已声明能力版本不匹配，不自动启动；手动确认后可尝试本次启动，成功运行后仍保留提醒。
`loadError` 表示包结构、清单、RPC 或平台等加载检查失败，非空时拒绝启用且不能通过确认覆盖；两项无对应问题时为 `null`，停用实例也返回检查结果。运行故障通过 `runtime.failure` 返回，不改写 `enabled`。
未通过启动准入的实例没有执行贡献或故障占位。恢复诊断使用 `runtime.failure.code=version_incompatible`（可确认尝试）或 `package_unloadable`（不能加载），`running=false`，不改写 `enabled`

删除前先停用实例，检查本节点的 `runtime.status`、`runtime.drainingRevisions` 和 `runtime.load.activeCalls`。实例仍启用、正在排空、有未结束调用或其他节点仍持有该平台的请求租约时，删除返回 `409`。插件可通过[管理扩展页面](#122-管理扩展页面与原始-api)提供账号、模型和业务绑定信息

手动启动软不兼容实例时，先读取该实例及目标包的 `version-plan`，向管理员展示 `compatibilityWarning`。
确认后通过 `instances/update` 提交 `enabled=true` 和原样返回的 `compatibilityConfirmation`，其中包含 `hostFingerprint`、`instanceId`、`instanceRevision` 和 `artifactSha256`。
服务端复核宿主、实例配置版本和目标包，缺少确认或确认过期返回 409；包无法加载返回 400。确认仅放行本次目标实例，不持久化，不放行其他实例，下次宿主启动重新检查。
创建软不兼容实例时先保存为停用，再读取计划确认启动；停用请求不接受确认信息

`configurationRequired` 由当前制品 schema 与已保存的普通/敏感配置实时派生，不写入数据库；它只表示仍缺少必填值。停用实例也不能保存
类型错误、非法 schema 或把敏感字段混入普通配置

`apiDeprecations` 为仍受支持的旧接口提示数组，包含 `capability`、`version`、`replacementVersion`、`introducedIn`、`remainingReleases` 和 `migration`。
`introducedIn` 在首次正式发布前为 `null`；`remainingReleases` 表示还会支持的后续正式版本数，不计预发行。提示不改变启停状态或阻止安装，无弃用提示时为空数组

#### 版本切换与私有状态

私有状态通过 [SDK 回调](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#状态日志与迁移)访问，不提供任意读写的管理 HTTP 接口。
升级若需要迁移，实例可能暂时停用；迁移失败且发生并发配置变更时保持停用，不覆盖管理员的新配置。
版本切换只接受同一插件已安装且已接受的制品，`expectedRevision` 必须等于实例列表中的 `revision`，过期请求返回 409。
`version-plan` 返回 `instanceRevision`、`artifactSha256`、`configuration`、`secretFields`、`bindings`、`restored`、`compatibilityWarning`、`compatibilityConfirmation` 和 `loadError`。
`restored` 表示使用了目标版本的配置快照，兼容字段适用于当前包和版本切换目标；无软不兼容时确认信息为 `null`。没有快照时按首次安装的规则补充缺失的 schema 默认值，保留当前显式值；功能范围按能力与阶段映射到目标声明，
新能力使用默认绑定，已关闭的既有能力继续关闭，客户端认证仍须显式身份映射。草稿不代表已通过校验

`switch-version` 重新生成草稿并执行准备与提交，名称和启停状态保持不变。不兼容设置返回 400，启用软不兼容目标但缺少风险确认返回 409，当前设置不变；
可读取草稿并通过 `instances/update` 携带原 `expectedRevision` 提交修正。不会推断字段改名或丢弃未知参数与密钥

每个实例、制品摘要保存一份最近启用时提交的配置快照，包含普通配置、secret 与 binding，停用草稿不覆盖快照。
`rollback` 只接受有快照的较早语义版本，恢复该版本设置并重新检查平台、配置与私有状态，保留当前名称与启停状态。
快照与实例修改共享事务，不从审计日志重建，也不恢复私有业务数据；删除实例或制品时删除对应快照

#### 完整信任与受管资源

安装并启用插件意味着完整信任其代码与行为，安全由安装者承担。清单与握手不包含权限声明，宿主回调不按访问域或阶段授权，参见[插件信任说明](plugins.md#完整信任)

回调保持类型、期限、取消、实例 revision、资源归属和事务一致性检查。模型调用可显式选择 Key，按所选 Key 的准入、预算、用量与计费合同执行；省略 Key 时继承现有模型父请求身份

受管 HTTP 不限制插件目标地址段。宿主解析 DNS，连接保留原始 Host 与 TLS 域名校验；出口可继承调用范围、指定账号或按代理 ID 选择，无显式代理时使用部署默认出口，连接失败不自动回退直连，重定向不自动跟随。
显式代理选择与目录查询见 [SDK 网络回调](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#网络)

#### 能力绑定与范围

`bindings` 通过 `contribution` 指定清单已声明的贡献项，并包含该贡献项声明支持的 `stage`、顺序和失败策略；
尚未声明、尚未注册或阶段不匹配的贡献项不能启用。
首次安装生成的默认实例会为适用贡献项的每个声明阶段创建 binding；`observer` 分别创建完成与 WebSocket 两类事件绑定。
默认 `order=0`、所有范围数组为空。观察固定使用 `observe`。路由、账号调度、重试、中间件和上游适配器固定使用 `reject`。不合规的 `failurePolicy` 无法通过校验。
命中插件后，路由失败终止选路，重试策略失败终止恢复并保留原始上游错误，中间件故障不会代调下游。继续执行需要插件明确返回未处理、委托或调用 `next`。
`provider`、`model_catalog`、`management`、`command_line` 和 `maintenance` 按清单声明注册，不接受 binding；
`frontend_authentication` 必须由管理员显式配置身份映射，也不自动创建

`middleware` v7 分别配置 `http`、`websocket`、`service`、`request`、`attempt`、`outbound`。选号前 `request` 的 [`account_relation`](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型请求与-attempt) 为 `unknown`，选号后 `attempt` 与 `outbound` 共享只读值 `same`、`different` 或 `unknown`

| 阶段 | 可用范围 |
| --- | --- |
| `http`、`websocket`、`service` | Key、分组、Provider、模型数组均须为空。HTTP 默认全路径，声明 `httpPaths` 后仅[匹配路径](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#http-入口)调用并执行故障策略。WS 可订阅指定的原生 Responses 下行错误 |
| `request`、`routing` | Key、分组、公开模型。Provider 须为空 |
| `attempt`、`outbound`、`upstream`、`scheduling`、`retry`、`observation` | 可使用 Provider 范围 |

`scheduler` v6 每实例最多绑定一次，阶段为 `scheduling`，`failurePolicy` 只允许 `reject`。各实例的调度绑定范围不得重叠，每轮最多匹配一个实例。未命中或插件主动返回合法的 `Delegate { rules }` 时由宿主选号。匹配到的实例不可用、调用失败、超时、回包异常或调度决定无效时，终止选号并记录 `account_policy_unavailable`，不转交内置策略、后续插件或备用平台。见 [SDK 账号调度](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#账号调度)

`upstream_adapter` 每实例最多绑定一次，阶段为 `upstream`，失败策略为 `reject`。`providerIds` 可为空，显式指定时只接受 `openai` 和 `xai`。每个账号按发布顺序使用首个匹配的适配器；命中但不可用时，该账号不能改走原生上游。提供目录模型的适配器须声明可公开的账号范围，见 [SDK 适配器绑定](../backend/crates/gateway-plugin/sdk/docs/upstream-adapters.md#声明与绑定)

`outbound` 准备原生 Provider 交给 transport 的请求，覆盖 OpenAI Provider 的 Responses HTTP / WS、Messages 生成与原生输入计数、Images、Search、媒体文件与 MCP 工具调用、Live 创建，以及 xAI 原生生成。
它使用最终上游模型匹配范围，下一层返回准备后的请求，不执行发送；字节、headers、HTTP 方法和目标的合同见 [SDK 出站请求准备](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#上游出站准备)。
该阶段不包括 OAuth、额度刷新等后台请求，也不包括由 `upstream_adapter` 自行执行的发送

`observer` 固定使用 `observation/observe`，必填 `event` 为 `request_completed` 或 `websocket_response`。
每种事件最多一条绑定，可分别设置请求范围；同一实例两类事件的 `order` 必须相同。其他能力不接受非空 `event`。
完成事件完整提供终态、用量、费用与耗时，订阅不裁剪字段

```json
{
  "contribution": "acme.request-observer.observer",
  "stage": "observation",
  "event": "request_completed",
  "order": 10,
  "failurePolicy": "observe",
  "clientKeyIds": [],
  "accountGroupIds": [],
  "providerIds": [],
  "models": []
}
```

范围数组缺省或为空表示不限制该维度；同一数组中的条件取并集，不同维度取交集，全部为空表示全局。
普通绑定中的 `clientKeyIds` 和 `accountGroupIds` 只引用已有资源，不登记资源归属。保存启用实例时校验存在性。引用被删除后仍可停用实例，
保留原绑定供管理员修订，重新启用前必须修正引用。账号组范围使用请求开始时
Client Key 已冻结的绑定组（含绑定但禁用的组），不按最终选中账号重新解释；全账号 Key 没有绑定组。
Provider 范围匹配最终实际尝试的 Provider；未进入 Provider 的拒绝不会命中有限 Provider 范围。
除上述使用最终上游模型的 `outbound` 阶段外，模型范围按客户端请求的公开模型 ID 匹配。配置发布不改变在途请求的匹配范围，同一实例不会因命中多个组而重复调用

`frontend_authentication` binding 只能使用 `authentication` 阶段。仅当认证器明确返回 `NotMatched` 时，`failurePolicy` 决定拒绝（`reject`）或使用原生认证（`delegate`）。插件拒绝、异常或身份无映射时均拒绝。通过
`identityBindings: [{ "principal": "...", "clientKeyId": "..." }]` 明确映射外部身份；其他范围数组必须为空。
普通 binding 不能携带 `identityBindings`。已停用、删除或不再授权的 Key 不会因映射恢复访问

实例不为管理页面或命令行预绑定模型执行 Key。管理页面经[模型桥](#122-管理扩展页面与原始-api)在每次调用时显式提交 `clientKeyId`；
CLI 插件也须在具体调用中选择当前 Key。管理员身份本身不提升为推理身份；模型桥用 Key ID 选择身份，不在桥参数中传递 Key 明文

观察失败只记录诊断，不改变响应、路由、标准 Usage 或账单。完成事件最多派发一次；上游 WebSocket 事件按请求保序，
原始帧通过独立载荷传递，完成通知不等待消息队列排空。过载可能丢弃事件，不承诺进程崩溃后的持久投递。
尚未通过重新鉴权、未建立冻结请求上下文的失败不触发完成观察；下游消息改写使用 `websocket` 中间件，普通响应流改写使用请求中间件

#### 发布状态

启用或修改时先准备候选进程及目录，再提交和发布；失败不替换正在运行的集合。
切换后在途请求保留原版本，其引用排空后回收旧进程

| 字段 | 含义 |
| --- | --- |
| `enabled` | 期望启用状态 |
| `publishedRevision` | 当前已发布的全局配置版本 |
| `running` | `runtime.status == "running"` 的派生值；不代表插件业务或外部服务健康 |
| `runtime.status` | 当前进程观察到的运行状态，独立于期望启用和发布版本 |
| `runtime.actualRevision` / `actualArtifactSha256` | 当前发布集合持有的实例版本与制品摘要，无对应会话时为 `null` |
| `runtime.failure` | 脱敏后的 `{ code, message }`；没有已知失败时为 `null` |
| `runtime.drainingRevisions` | 仍被在途工作持有的旧实例版本 |
| `runtime.load` | 当前发布会话的资源采样；无对应会话或诊断不可用时为 `null` |

`runtime.status` 包括 `disabled`、`awaiting_publication`、`preparing`、`running`、`blocked`、
`preparation_failed`、`faulted`、`draining` 和 `unknown`。`running` 要求配置匹配、当前会话就绪且发布集合可服务。
已启用实例缺少运行诊断时返回 `unknown`，不根据发布版本推断运行正常，也不制造失败原因；已停用配置仍可确定为 `disabled`

`runtime.load` 与 `actualRevision`、`actualArtifactSha256` 指向同一会话，不汇总其他排空版本。
以下计数来自现有调用表和容量资源，采样不是原子快照，各项可能重叠，不能相加作为调用总数：

| 字段 | 含义 |
| --- | --- |
| `activeCalls` | 总在途名额，包含排队、等待取消确认及仍由响应流持有的调用 |
| `executingCalls` | 首结果前占用的执行名额 |
| `queuedCalls` | 等待首次执行的名额 |
| `resumingCalls` | 已挂起、正在等待恢复授权的调用 |
| `pendingCallbacks` | 驻留回调，包含已返回但插件尚未消费的结果 |
| `activeStreams` | 已交付首结果、尚未收到 End 的流；End 后仍待消费的缓冲继续计入 `activeCalls` |

### 12.2 管理扩展页面与原始 API

独立平台复用这些实例级入口。插件自行定义管理路由，通过 [provider v1](../backend/crates/gateway-plugin/sdk/docs/providers.md) 的领域方法读写自己的账号、凭据版本和模型目录。普通账号列表、详情、批量操作及导出只操作内置账号。编辑内置成员保留插件授权。停用[分组](#6-账号分组)会使对应授权失效，删除前须先移出所有插件账号

使用 Client Key 调用模型与自定义服务见[独立 Provider 端点](#独立-provider-端点)

`GET /api/admin/plugins/extensions` 需要管理身份，直接返回当前已发布的扩展数组。
每项包含 `target: { instanceId, artifactSha256, revision }`、`name`、`configurationSchema`、
`pages`、`routes`、`resources` 和 `callbacks`。schema 不是实例配置，不包含 secret 值。
页面目录的 `pages[].title` 与 `pages[].description` 分别用于宿主页面标题、副标题；未声明副标题时为 `null`。
目录来自冻结的插件注册结果，并与当前持久化实例复验；停用、换包或修改实例后旧目录项立即不再可用

以下用 `{target}` 表示 `{instanceId}/{artifactSha256}/{revision}`，`{path}` 表示包内已声明的相对路径：

| 方法 | 路径 | 身份与响应 |
| --- | --- | --- |
| 已注册方法 | `/api/admin/plugins/extensions/{target}/api/{path}` | 管理身份；插件原始响应 |
| GET | `/api/admin/plugins/extensions/{target}/resources/{path}` | 管理身份；已校验的静态字节 |
| POST | `/api/admin/plugins/extensions/{target}/resources` | 管理身份。提交 1–128 个不同的资源路径组成的数组，按顺序返回 `[{ contentType, body }]`。正文为 Base64，单项原始字节最多 1 MiB，合计最多 8 MiB。只读取目标版本已声明的资源。已缓存同一目标的资源时可带 `?validateOnly=true`，仍提交完整路径列表。通过相同的授权与资源检查后返回空 `204` |
| POST | `/api/admin/plugins/extensions/{target}/models/responses?clientKeyId=<ID>` | 管理身份；原生 Responses JSON 或 SSE |
| POST | `/api/admin/plugins/extensions/{target}/callback-tickets` | 管理身份；返回一次性回调票据 |
| GET | `/plugins/resources/{target}/{path}` | 无须登录，但资源须声明公开且制品已被接受 |
| GET | `/plugins/callbacks/{target}/{path}` | 无须登录，但必须携带有效且未消费的 `state` 票据 |

实例目标失效返回 409，不重放原操作。刷新浏览器页面后读取最新扩展目录。尚无可用发布视图时返回 503。
所有入口都要求当前实例仍启用、制品已接受且版本匹配；公开资源与回调按插件注册内容开放。
公开入口不是读取任意包文件的路径。
单项静态资源最多 1 MiB，总量最多 8 MiB；资源必须同时出现在制品清单和注册结果中

管理 API 转交方法、相对路径、查询字符串、完整请求头、宿主请求关联与原始正文，保留 Cookie、认证头、
重复头与非 UTF-8 值。仅接受注册的方法、路径和内容类型。查询最多 8 KiB，请求正文最多 1 MiB，GET/HEAD 不接受正文。
响应正文最多 1 MiB，并受宿主非流式响应缓冲预算约束。响应状态码为 200–599，内容类型须在注册列表内，204/304 不允许正文。
插件返回的完整响应头在 HTTP 语法校验后覆盖默认值。插件操作失败可能发生在副作用之后，不自动重试

插件原始响应与模型协议响应带宿主保留的 `X-CPR-Plugin-Response: 1`，插件不能覆盖此字段。
宿主管理错误不带此标记；页面桥据此区分宿主 Problem 与插件正文，仅宿主 `/problems/auth/session-required` 触发[统一会话恢复](#统一登录与会话)

- **缓存**　动态 API 与登录回调用 `Cache-Control: no-store`。静态资源成功返回 `private, no-cache` 和内容 ETag。复用前重验管理员身份（公开资源除外）、实例版本及授权。通过且 `If-None-Match` 匹配才返回空 `304`。停用、换版或授权变化后拒绝旧目标
- **隔离**　默认 nosniff、no-referrer 及限制性 CSP，动态处理器可显式覆盖。管理页 iframe 只允许脚本，无父页同源权限，禁用联网、弹窗、表单、嵌套页及顶层导航
- **[宿主桥](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#管理页面公开入口与-cli)**　仅访问已声明路由，不能切换实例或版本。HTTPS 外链须管理员在宿主确认后开新标签

模型桥只接受严格的 `clientKeyId` 查询参数和 Responses JSON 正文；传输正文与解压后的正文均最多 8 MiB。
服务端先复核固定目标与实例 revision，再按 ID 查询当前 Client Key，并使用普通 Responses HTTP/SSE 执行链；
因此仍执行当前 Key 的准入、账号范围、预算、用量、计费与请求插件链，包括发起页面所属插件自己的适用 hook。
这不是嵌套的宿主模型回调，管理身份本身也不提供推理身份，Key 明文不会离开宿主

等待首帧、非流式生成和流式正文交付期间约每秒复核一次固定目标与实例 revision。实例停用、制品或 revision
变化以及访问资格失效会取消底层执行并停止响应。成功或协议错误沿用 Responses 内容类型，并返回可检索的
`x-request-id` 与 `x-gateway-request-id`。模型插件读取完整请求头，响应头不按插件身份裁剪；
页面桥传递模型响应的状态码、浏览器 `Headers` 可读取的全部字段和正文，包含任意内容类型的错误响应。
模型返回的 409 交给插件处理。宿主拒绝过期页面时，管理端重新加载页面信息，不重放模型请求。
内置页面桥最多并发 4 个模型请求，每次拉取最多 64 KiB，总期限 10 分钟；页面在已收到响应后 30 秒不继续拉取会取消，
等待首个响应本身不受该空闲计时误杀

票据请求为 `{ "path": "oauth", "ttlSeconds": 60 }`，有效期只允许 1–600 秒；响应数据为
`{ "state": "<一次性不透明票据>", "expiresAtMs": 0 }`。state 绑定签发管理身份、实例、制品、版本与路径，
不得记录或截图。公开回调只接受无正文的 GET，查询参数必须恰好包含一个 `state`；过期、错路径、跨实例、
并发重复或已消费票据均拒绝。宿主在执行前原子消费票据，因此超时或插件失败后不能重放。
公开调用使用 `public_management` 阶段，插件可以使用宿主回调；票据仍用于关联和消费一次登录流程。
票据用于受控接收第三方返回结果，不代替敏感管理操作的身份校验
