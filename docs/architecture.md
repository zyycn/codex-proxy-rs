# Codex Proxy RS 架构

HTTP 字段见[接口文档](api.md)，部署参数见[部署文档](../deploy/README.md)

| 阅读目标 | 章节 |
| --- | --- |
| 确定概念和修改位置 | [系统定位](#1-系统定位)、[运行拓扑](#2-运行拓扑)、[Workspace](#3-workspace-边界)、[Core 内部职责](#33-gateway-core-内部-owner) |
| 理解多节点协作 | [部署角色](#部署角色)、[共享准入](#并发等待)、[跨节点续接](#跨节点复用原连接)、[部署与运维](../deploy/cluster.md) |
| 跟踪一次请求或增加协议字段 | [请求生命周期](#4-数据面请求生命周期)、[请求策略](#请求策略与事实)、[协议边界](#5-provider-与协议边界)、[路由与结算](#6-路由账号范围与-continuation) |
| 修改管理配置、导入或登录 | [控制面与发布](#7-控制面与-revision)、[后台导入](#后台账号导入)、[登录身份](#登录与查询身份) |
| 调整账号与上游行为 | [账号模型目录](#账号模型目录)、[出站代理](#账号出站代理)、[凭据与额度](#凭据额度与主动重置) |
| 接入扩展或修改界面 | [插件扩展](#31-插件扩展)、[插件 SDK](../backend/crates/gateway-plugin/sdk/README.md)、[前端职责](#34-前端模块职责)、[管理端主题](theme.md) |
| 判断取消、重启和恢复的影响 | [状态与资源所有权](#8-状态所有权)、[启动与关闭](#启动与关闭)、[数据库恢复](#数据库恢复) |
| 解释记录、错误和后台任务 | [观测与任务](#10-观测错误与后台任务)、[错误边界](#错误与诊断三层边界)、[请求记录](#请求记录与交付) |
| 检查改动与验收 | [修改与验收](#12-修改与验收)、[后端自审](#后端自审)、[验证命令](#验证命令) |

## 1. 系统定位

Codex Proxy RS 支持单机与集群，提供模型请求、管理和 Key 用量查询。内置 OpenAI、xAI、Antigravity。插件可扩展请求和管理操作，也可按实例注册[独立平台和服务端点](#独立-provider-的发布与调用)。Client Key 通过分组限定账号

| 概念 | 所有者与含义 |
| --- | --- |
| Provider 身份 | `ProviderKind` 标识平台。`ProviderOrigin` 区分内置平台与插件平台，后者还记录插件和实例 ID |
| 入站协议 | `gateway-protocol` 定义线协议标识和纯解析，API 标记输入格式；当前正文经过转换后由转换入口更新协议标识 |
| 认证方式 | Provider 解释账号 credential schema，并生成对应上游认证材料 |
| 上游协议 | Provider 根据所选账号的配置与能力决定实际发送格式，调用协议层转换器 |

Provider 注册名与协议标识分别维护，同名也不能互换

## 2. 运行拓扑

```mermaid
flowchart TB
  Client[API 客户端 / 管理端] --> API[gateway-api]
  Host[gateway-host] -. 生命周期与后台任务 .-> API
  API --> Core[gateway-core<br/>请求执行]
  API --> Admin[gateway-admin<br/>管理用例]
  Core --> Registry[Provider 注册与执行]
  Admin -->|内置管理端口| Builtin
  Registry --> Builtin[OpenAI / xAI / Antigravity]
  Registry -->|独立平台| Plugins[Plugin Runtime / 插件进程]
  Core -. 请求扩展 .-> Plugins
  Admin -. 安装与发布 .-> Plugins
  API -. 入口与管理扩展 .-> Plugins
  Builtin --> Upstream[上游服务]
  Plugins --> Upstream
  Core --> Store[gateway-store]
  Admin --> Store
  Builtin --> Store
  Store --> PG[(PostgreSQL)]
  Store --> Redis[(Redis)]
  Store --> Object[(S3 / R2)]
```

[`backend/apps/gateway`](../backend/apps/gateway/src/bootstrap/server.rs) 是唯一组合根，初始化 Host 与存储，汇集 Provider Bundle，向 Core、Admin、API、插件运行时及 Worker 注入端口。箭头表示运行时调用

### 部署角色

单机默认 `serve --role all`，迁移、接流与后台任务同进程。集群用同一程序分角色运行，由部署方调度、分流及升级，无需访问编排平台 API

| 角色 | 职责 | 退出后的处理 |
| --- | --- | --- |
| `migrate` | 只连接 PostgreSQL，执行内置迁移 | 成功退出后再启动目标版本，常驻进程只读校验迁移记录 |
| `cluster` | 只读核对已初始化的部署。`check` 检查 Redis 标记，`recover-empty-redis` 仅在整库为空时补写并回读标记 | 不启动服务，按[协调存储恢复步骤](../deploy/cluster.md#协调存储丢失或回档)核对后再接流 |
| Gateway | 提供模型与管理 API、静态页面，执行[账号导入](#后台账号导入)，负责请求准入、连接、观测写入和[费用结算](#client-key-限额与结算) | 其他 Gateway 可接收新请求，结算已有终态的费用。原进程的连接和排队中的请求正文无法转移 |
| Worker | 执行[账号维护、统计、清理和备份](#worker-与账号冻结)及[插件维护](#调用资源与状态)，对外只提供探针 | 其他 Worker 按各任务的租约、持久进度和幂等约束接管 |

Store 负责[只读预检](../deploy/cluster.md#只读预检)、迁移及集群启动时的历史校验，请求路径不查版本。仅 `migrate --rolling` 提交的[相邻兼容批次](../backend/migrations/README.md#滚动迁移)允许旧构建在新结构上重启。部署方核实跨版本协议兼容性

Gateway 与 Worker 分别订阅变更并[核对配置版本](#7-控制面与-revision)

- **部署**　首个常驻进程在 PostgreSQL `runtime_settings` 绑定部署 ID、时区与 Redis 协调代次。初始化后标记缺失或代次不符时，就绪失败，停止准入、续租与连接委托。标记一致仍可能丢键，切主或回档须[隔离核对](../deploy/cluster.md#协调存储丢失或回档)
- **实例**　每次启动生成新 ID。就绪且未排空的 Gateway 每 5 秒向 Redis 登记直连地址。[地址过期](../deploy/cluster.md#单个-gateway-失联)不释放业务租约，复用地址不继承连接
- **存储**　业务库与可写 Redis 主节点各一个，统一核权、准入与计费。进程限制连接池和批量读写规模，部署方负责[容量](../deploy/cluster.md#评估共享存储容量)、高可用及切主

## 3. Workspace 边界

| 路径 | 责任 |
| --- | --- |
| `backend/apps/gateway` | 读取顶层配置、连接 Bundle、注册 Provider 与 Worker |
| `backend/apps/plugin-cli`（包名 `codex-proxy-plugin-cli`） | `cpr-plugin` 校验输入、运行工程测试、打包与发布。仓内只依赖 SDK，不参与网关运行时加载 |
| `gateway-protocol` | 跨层共享的 Responses、Messages 与 CPR 互联线协议、纯协议转换、SSE 编解码与无业务 owner 的解析事实，不依赖其他 workspace crate |
| `gateway-core` | Provider 注册视图、operation、canonical event、请求快照、路由、准入、attempt 协调、交付边界和计量 |
| `gateway-admin` | 管理领域、用量查询范围、互联共享查询与上游同步、Provider/Store 端口、审计语义、备份与历史保留策略 |
| `gateway-api` | HTTP/WS/SSE 解码与交付、Admin 与 Key 用量 wire、静态 Web UI；不直接访问 Store 或具体 Provider |
| `gateway-store` | PostgreSQL、Redis、S3/R2、`pg_dump` 适配器；不拥有业务策略 |
| `gateway-egress` | Host 与 Provider 共用的账号出站入口和 HTTP / WebSocket 出口选择，按目标应用环境代理和绕过规则 |
| `gateway-host` | 配置加载、日志、HTTP 生命周期、Worker 监督与历史保留任务、系统更新、互联 HTTP 与外部价格源适配 |
| `gateway-plugin/sdk`（包名 `gateway-plugin-sdk`） | 公开插件清单与线协议，独立于网关领域；异步收发通过可选 `io` feature 提供 |
| `gateway-plugin/runtime`（包名 `gateway-plugin-runtime`） | 插件包校验、能力适配、双向 RPC 与发布集合；通过 Host 管理子进程和受管 HTTP |
| `providers/openai` | OpenAI Codex OAuth、API Key 凭据、账号资格与会话归属、目录、额度和 Responses/Messages/Images/Search、视频、Sound、听写和 Live 传输 |
| `providers/xai` | xAI OAuth session、API Key、账号资格与会话归属、目录、额度和原生 Responses 传输 |
| `providers/antigravity` | 个人账号 OAuth、GenAI API Key 与凭据文件、体验与模型目录、套餐和模型分组额度、原生生成与人工计费，以及 Desktop／CLI 发布资料和请求身份 |
| `frontend` | 内置平台业务管理、全局资源管理与 Key 用量页。独立平台的业务页面由插件提供 |
| 独立仓库 `codex-proxy-ui` | 管理端与插件页面共用的 Vue 基础组件、纯主题算法和样式，不依赖宿主业务状态、路由或 API |
| 独立仓库 `codex-proxy-plugins` | 官方维护综合示例，依赖公开 SDK，Rust 处理器和已构建页面合成一个可安装包，不随宿主构建发版 |

依赖方向遵守四条规则：

1. Core 不依赖 HTTP 服务器／客户端、数据库、Redis 或具体 Provider；中间件端口使用 `http` / `http-body` 的值和流合同，不包含传输实现
2. Provider 之间不互相依赖，也不决定跨 Provider fallback
3. API 只调用 Core/Admin 抽象；Store 只实现端口
4. 具体实现只在组合根相遇

管理变更的审计意图归 Admin，Store 将实际提交的差异、实体标识与 revision 写入同一事务。发布与版本冲突处理见[控制面与 revision](#7-控制面与-revision)

[`benchmarks/`](../benchmarks/README.md) 是独立的 Rust 工作区。Core、数据库和插件 stdio 基准通过开发依赖调用后端库。stdio 基准在同一会话中驱动真实 SDK 子进程。请求驱动、被测网关与模拟上游分进程运行。后端工作区的构建、测试和发行镜像不依赖基准工具。

`frontend/` 独立管理 Node 依赖、锁文件和 ESLint，根目录不建立前端 workspace。
`modules/ui` 与 `modules/plugins` 是两个独立仓库的可选子模块，不加入宿主 Cargo 或 pnpm workspace，也不参与宿主发行构建。
固定依赖、安装许可与源码联调见[开发指南](development.md)；组件、主题和插件页面的消费边界见[主题架构](theme.md#架构概览)。
Pinia 持久化、登录、路由和业务请求由各应用持有

**[部署时区](../deploy/README.md#部署时区)**　Host 配置，组合根分发不可变的 `DeploymentTimeZone`。请求位置时区属于 Provider 身份，独立于部署日历

- Core `time` 换算时区和日历边界。Admin、Provider 定义查询范围与调度，Store 绑定 UTC 边界并管理事务
- 存储、传输、排序及 TTL 使用 UTC 时间点或时长，独立于本地时区
- API 按部署时区生成日期与事件文本，前端不重新格式化绝对日期或转换时区。相对时间见 [API 页面时间](api.md#页面时间合同)

### 3.1 插件扩展

`gateway-plugin/sdk` 定义双方通信合同，`gateway-plugin/runtime` 将插件贡献接入 Core 与 Admin 的端口。宿主负责授权、租约、事务、审计与资源回收，插件决定自身触发条件及跨资源业务流程。安装接受、实例启动准入和发布是三个独立步骤，见[制品、配置与发布](#制品配置与发布)

下图表示组合根接线后的运行时协作

```mermaid
flowchart LR
  API["管理端 / API"] --> Admin["Admin<br/>制品接受、配置、绑定"]
  Admin -->|持久化| Store["Store<br/>包体、接受事实、配置与私有状态"]
  Admin -->|校验与准备| Runtime["Plugin Runtime<br/>包校验、能力适配、RPC"]
  Core["Core<br/>请求执行与发布快照"] -->|调用扩展| Runtime
  Runtime <-->|SDK 协议| Plugin["插件进程"]
  Runtime -->|受管资源| Host["Host<br/>进程、网络、Worker"]
  Runtime -->|账号事务端口| Admin
  Runtime -->|身份查询端口| Core
  Runtime -->|模型执行端口| Core
```

#### 职责与源码入口

| 模块 | 负责什么 | 不负责什么 |
| --- | --- | --- |
| [SDK](../backend/crates/gateway-plugin/sdk/README.md) | 清单、调用数据、消息与帧；可选 `io` 会话辅助 | 不依赖其他 workspace crate，不启动宿主 |
| [Runtime](../backend/crates/gateway-plugin/runtime/src/lib.rs) | 校验包与声明、准备能力集合、RPC 与资源回收 | 不持久化安装选择，不重新决定账号资格或费用 |
| Core | 发布不可变扩展快照；准入、路由、租约、请求交付与计费 | 不解释插件私有协议与存储格式 |
| Admin / Store | 制品接受与配置用例 / 事务、版本校验、持久化与审计 | 缓存目录和进程内状态不能替代数据库事实 |
| Host | 下载、受管 HTTP、子进程容量与生命周期、维护任务监督 | 不解释插件业务协议 |
| [Plugin CLI](../backend/apps/plugin-cli/README.md) | 通过 SDK 校验清单，编排受信工程的 Cargo 测试，生成平台包与摘要 | 仅显式确认后通过 GitHub CLI 发布，安装、授权和实际注册归宿主 |

#### 发布与执行边界

[SDK 能力声明](../backend/crates/gateway-plugin/sdk/src/capability.rs)定义版本、可选阶段和挂载方式，[方法目录](../backend/crates/gateway-plugin/sdk/src/client/plugin/methods.rs)关联注册要求、RPC 名称与类型。Runtime 在启动插件前把实例配置编译为[绑定计划](../backend/crates/gateway-plugin/runtime/src/generation/bindings.rs)，复用已校验的阶段、顺序、作用范围、订阅和身份映射。握手后核对实际注册与清单，再将同一份计划装配到本代会话

| 注册或挂载 | 组合方式与故障边界 |
| --- | --- |
| [独立 Provider](#独立-provider-的发布与调用) | 按实例注册平台、模型和自定义端点，按同一代次分派。宿主不自动重放自定义端点请求 |
| 模型目录、管理、命令行、维护 | 随实例注册。目录与实例同代发布，管理和命令按调用返回结果，维护由后台任务监督 |
| 入口认证 | 显式身份映射。仅主动未匹配可按配置使用原生认证 |
| 路由、调度、重试 | 共享调用资源、事实投影边界和决定解码。按序处理路由与重试，只有主动未处理或委托才进入下一项。调度独占匹配范围 |
| 中间件、上游适配器 | 中间件可直接返回或显式调用一次 `next`。上游适配器负责终端执行。实例不可用或调用失败时，宿主不会代调下游、重放请求或切换到原生实现 |
| 观察 | 按事件订阅，旁路投递。失败不影响已经交付的响应、计量或结算 |

Core 区分未匹配、有效业务决定与调用故障。重试策略只可收窄既有恢复路径。准备和流中失败的待决操作由执行会话持有，中断读取后继续原决定。批准前不消耗下一次尝试，故障停止恢复并保留原始错误，请求期限和外部取消独立生效

目录随扩展快照冻结。直接别名按发布顺序取首个匹配，只解析一次。重复或目标缺失不阻塞发布。列举、详情、执行共用绑定。适配模型继承同实例适配器的协议与账号范围，再按[账号模型目录](#账号模型目录)收窄

插件可提出[账号调度决定](#智能调度)、声明转换能力或终止恢复路径。Core 按当前正文、请求阶段功能和附加上游需求筛选候选账号，裁决准入与重放。插件无法通过宿主回调领取队位、持有账号租约或提交会话绑定。attempt 改写不影响已领租约。见 [SDK 请求扩展](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#请求扩展)

#### 新需求改在哪里

| 需求 | 改动位置 |
| --- | --- |
| 接入自定义 HTTP 或 WebSocket 服务 | 在[独立 Provider](../backend/crates/gateway-plugin/sdk/docs/providers.md) 中声明端点和操作，实现业务协议。宿主复用现有鉴权、准入和结算 |
| 按用量给一组账号打分 | 在独立插件的调度处理器中读取已有事实，返回带 `Score` 规则的委托决定。打分公式和业务阈值由插件维护 |
| 开放一项宿主操作 | 在所属[领域入口](../backend/crates/gateway-plugin/sdk/src/client/domains.rs)定义类型化方法，按[宿主回调](#宿主回调)选择处理位置 |
| 增加一种通用调度规则 | 以 `Score` 为例，SDK 定义取值，Runtime 转换决定，Core 校验候选并[按分数选号](../backend/crates/gateway-core/src/account/selection.rs)。三个平台共用[调度执行器](../backend/crates/gateway-core/src/engine/scheduling/executor.rs)，无需分别实现评分 |
| 增加平台独有的资格条件 | 由对应 Provider 在候选快照和提交前检查。只有插件需要据此决定时才扩充对外事实合同 |

#### 制品、配置与发布

[`PluginRuntime`](../backend/crates/gateway-plugin/runtime/src/generation/runtime.rs) 负责装配。[`PluginCallbackPorts`](../backend/crates/gateway-plugin/runtime/src/callback/ports.rs) 组合宿主端口，`ValidationResources` 管理并行校验、暂存额度和配置模式缓存，`ExtensionIndexes` 汇集扩展索引。[`Generations`](../backend/crates/gateway-plugin/runtime/src/generation/lifecycle.rs) 管理候选准备、实例复用与排空。实例弱索引的锁串行化准备，已发布代次的读取不等候制品校验或进程启动

| 阶段 | 约束 |
| --- | --- |
| 接受 | 预检只读。管理员按制品摘要确认完整信任。宿主范围或能力版本不符仍可接受可加载包。新实例合并默认值和绑定，完整且兼容才自动启用。已有实例保留版本和配置 |
| 准备 | Runtime 核验结构、摘要、清单、RPC、平台、宿主及能力版本。恢复时无法加载或不兼容的实例仅留诊断及原启用配置，不启动或注册 |
| 特批 | 仅放宽宿主范围或能力版本。Admin 核对实例、摘要、配置 revision 和宿主指纹。仅本次准备、迁移、发布有效，重启重验，包校验不可豁免 |
| 发布 | 启用或修改已启用实例须先准备成功。Core 同代发布数据面及管理扩展。在途沿用旧集合，管理调用另核版本和身份 |

- **持久化**　Admin 定义投影，Store 原子保存信任、密钥、绑定与版本。Runtime 只缓存不可变制品的静态检查。单次变更可按摘要复用包，授权、绑定、配置及状态每次复核
- **并发**　按完成顺序补位，按快照顺序合并贡献。注册后释放归档与解包字节，进程监控持私有目录租约至退出。就绪且实例、制品、配置版本与信任一致时可跨集合共享。弱索引不保活，末位使用者退出才关进程
- **故障**　按实例隔离。准入后准备失败按绑定处理，认证不得降级，命中不可用的[账号调度](#智能调度)实例时终止选号。目录恢复失败时，隐藏并拒绝本进程上一份已发布快照中该实例的有效模型名及别名，防止同名误路由。忽略在途旧目录，恢复或停用后解除
- **进程通信**　同一实例复用一对标准输入输出管道。Runtime 在取得字节额度和队列名额后分配调用编号。[宿主写泵](../backend/crates/gateway-plugin/runtime/src/rpc/writer.rs)按协商大小交错发送大正文，SDK 收齐后再交付，取消时丢弃未完成的正文。插件侧写泵只允许控制帧越过其他父调用。未协商分片时使用 RPC v9 完整帧。详见[帧与会话](../backend/crates/gateway-plugin/sdk/README.md#帧与会话)和[单进程基准](../benchmarks/src/scenarios/stdio/README.md)
- **失效范围**　结果解码失败只结束本次调用。帧封装、关联或传输损坏才终结共享会话。配置或 revision 无法确认时暂停新请求

#### 请求组合与设置

| 边界 | 组合与执行责任 |
| --- | --- |
| HTTP 与下游 WebSocket | API 在路由匹配前组合 HTTP，持有升级、socket 与断连。消息中间件在解析前或写入前处理整条消息，插件调用不占用传输写锁。替换未提交的响应时释放对应资源 |
| request、attempt 与 outbound | Core 组合单次续体，逻辑请求顺序进入、结果逆序返回。Provider 取得租约后根据状态归属或原会话绑定确定账号关系，供本次 attempt 与 outbound 共享。生成最终出站副本后组合 outbound，整条返回链完成才允许发送。精确续接仍由原连接拥有 |
| 主动 HTTP 与公开服务 | 内部 HTTP 复用 API 总路由。主动服务调用经 Admin 的类型化注册表组合一次。子调用继承发起身份、冻结计划和取消，不得因经过其他插件而扩大权限 |
| 受管上游适配器 | 作为相应 Provider 的单次 attempt 终端。Core 调度账号，Provider 解释凭据和计价，Runtime 绑定账号版本并转换事件，Host 负责网络收发。适配器无法另行提交账单 |

Runtime 发布时编译绑定，调用时分别匹配路由、调度和重试。未命中则跳过输入投影。同一请求或连接可复用冻结入口投影，阶段改写头单传。HTTP 每次按入口路径匹配，即使进程启动失败也保留制品声明的范围。未改写的字节及响应顺序原样保留。父调用关闭时封存未完成发送，停止分派

Core 从逻辑请求开始记录受管出站与主动服务调用的副作用。Provider 未发送也须检查前置阶段。仅当冻结计划未挂服务中间件且 `request` 插件直接调用原生只读 `pricing.evaluate` 时例外

`RequestSettings` 与扩展计划取自同一冻结快照。按宿主默认、Key 默认、显式覆盖依次计算。换 Key 重算默认值，在途沿用旧快照。路由、重试与适配器共享正文预算，期限从原始请求开始。Responses WebSocket 逐轮认证，连接独立于 101 响应正文

#### 宿主回调

[SDK 宿主客户端](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#宿主资源回调)按领域组织主动调用。三类入口共用 RPC 的 `Callback` 帧，由 Runtime [统一校验](../backend/crates/gateway-plugin/runtime/src/callback/dispatch.rs)父调用身份、期限、取消和回调预算。为新增操作按下表从上到下选取一个入口，失败不换通道重试

| 操作需要什么 | 入口和职责 | 示例 |
| --- | --- | --- |
| 依赖父调用持有的资源或当前阶段 | 专用回调。Runtime 核对资源归属，随父调用回收句柄 | 分段读取 HTTP 正文、使用本次受管出站连接 |
| 可独立复用的业务用例 | 类型化公开服务。Admin 定义操作和输入输出，SDK 领域方法复用服务合同 | `host.settings().load()` |
| 已有路由的 HTTP 方法、状态码、响应头或中间件语义 | 内部 HTTP。API 按插件身份执行路由及其数据范围，依赖在线网关 | `host.admin().dispatch(request)` |

身份查询只读 Core 认证结果与冻结权限，执行时才申请资源、建子调用并确定结算归属。见 [SDK 中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#洋葱中间件)

#### 调用资源与状态

| 资源 | 归属与释放 |
| --- | --- |
| [调用与流](../backend/crates/gateway-plugin/sdk/README.md#通信边界) | Runtime 将流、回调与取消确认绑定父调用。SDK 报告挂起，可让出执行名额，Runtime 决定恢复。未消费结果仍占在途及回调额度。取消发送与确认分计，迟到结果无效。交付响应头后由正文所有者驱动流 |
| 宿主端口 | 身份、账号、代理、用量及模型均走端口。Admin 读取指定代理，Host 发送，失效不直连。Core 独立准入与结算。异步观察读取既定事实，失败不改响应或账单 |
| [受管 WebSocket](../backend/crates/gateway-plugin/sdk/docs/upstream-adapters.md#续接与连接回收) | Host 处理控制帧、断线及有界队列顺序交付。Runtime 按本轮预算验大小，独占取回原连接。心跳不延长空闲期。失效后释放连接、短留归属，由适配器裁决续接。宿主不迁移连接状态、不自动重放 |
| 维护 | Host 监督，Runtime 仅对账已发布实例。内部 HTTP 沿用鉴权与插件链，Worker 不开放业务路由。停用或替换先取消旧任务并等待结束。分组与 Key 的归属、实例版本、审计及原生写入同事务复核，停用保留资源，归属有效期间阻止管理员删除。删除实例解除归属 |

单机按实例串行维护。集群 Worker 竞争实例 Redis 租约（30 秒，每 10 秒续租，占用时 5 秒后重试），接管即对账，此后按配置变更或周期触发。PostgreSQL 会话锁互斥，仍须考虑前次调用的外部副作用

按实例与制品保存启用时的配置、密钥及绑定，切版优先恢复目标快照。[私有状态](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#状态日志与迁移)按实例、schema 及配置版本隔离

1. 不兼容迁移先停实例，排空本机旧请求持有的各版会话
2. 取 PostgreSQL 排他锁，暂存并原子提交。单机靠本地会话准入，读写仍验所有者。集群与独立 CLI 调用有私有状态的插件另持共享锁
3. 失败、取消或退出按版本清理暂存并恢复，不覆盖并发修改或自动重放

#### 信任与资源边界

- **进程**　与宿主同 OS 身份，无沙箱或访问域隔离，安装者承担风险。进程、RPC、下载、缓存与回调受容量和期限约束。Host 提供资源，Runtime 管协议、关联与生命周期
- **[帧与会话](../backend/crates/gateway-plugin/sdk/README.md#帧与会话)**　SDK 分离控制头、业务数据与原始字节，按信用拆流。Runtime 验序号和窗口，按消费归还信用，仅交付完整事件。重组单独限容，扩容失败只取消本次调用
- **容量**　两端独立限制排队字节，超预算单帧独占，控制消息预留名额。各能力限制事件、读取、响应收集和观察队列，不限制普通调用正文总量，也不保证进程内存上限
- **下载**　来源、凭据及代理按目标匹配，网络操作在事务外，提交前复核来源及代理版本
- **[业务归档](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#业务归档)**　与内置备份同源。Store 压缩至匿名临时文件，Admin 交付前审计，Runtime 绑定读取与释放至父调用。插件自行存储、调度和保留，不进内置备份队列
- **页面**　无同源权限的 sandbox iframe 通过固定目标宿主桥访问声明路由
- **发行**　官方身份只认受信发行物内的封口清单，普通安装不能指定 `builtin`。封口标记不具签名效力。更新及回滚校验发行身份，重启前提示启用插件兼容风险，确认不改启用配置或制品信任

安装到使用见 [插件使用](plugins.md)，清单与能力合同见 [SDK](../backend/crates/gateway-plugin/sdk/README.md)，
HTTP 字段见 [插件 API](api.md#12-插件管理)，更新与数据恢复见 [部署说明](../deploy/README.md#插件兼容与发行目录)

### 3.2 Rust 模块组织约定

后端目录模块使用 `mod.rs`。组合根的[架构测试](#验证命令)检查模块布局、可见性和依赖关系。审查时还需核实跨 crate 公开的必要性、职责归属和共享边界

1. **文件**　目录用 `目录/mod.rs`，叶子用 `名称.rs`。不混用 `名称.rs` 与 `名称/`，源码与测试均不留仅含 `mod.rs` 的目录
2. **门面**　`lib.rs` 和 `mod.rs` 声明子模块、按需导出及少量同层协调。crate 根公开配置、Bundle、端口及稳定合同。生产源码禁用内联 `mod name { ... }`、`#[path]` 或 `include!` 隐藏归属
3. **可见性**　子模块默认私有，`pub` 仅用于跨 crate 生产合同。adapter/provider 公开根模块由 allowlist 冻结，变更同步审计边界。测试及兼容路径沿用原有归属
4. **依赖**　模块职责间单向依赖。双向引用时把共享对象、端口或生命周期管理移至共同上层，同 crate 也不例外
5. **测试**　`tests/` 与 `src/` 平级并镜像目录，生产源码不含测试。`src/foo/mod.rs` 对应 `tests/foo/mod.rs`，`src/foo/bar.rs` 对应 `tests/foo/bar.rs`。允许无对应测试，额外场景放最近的职责目录。根级 `support` 及辅助模块、冻结的 crate/workspace 架构场景除外

同一职责的实现分片聚合到所属目录，例如 `transport/client/{backend,catalog,json,live,messages,stream}.rs`、
`postgres/client_budgets/{store,buffer,windows}.rs` 和 `system_update/swap/{release,paths}.rs`。相同前缀本身不代表同一职责，独立授权能力和业务合同仍保留各自 owner

较大的模块门面只负责组合和 re-export：账号 Admin HTTP 边界按 `wire`、`credentials`、`handlers`、
`presenter` 划分；观测用例按 `service`、`insights`、`billing` 和 `dashboard` 分离协调与纯投影。
Provider 执行按 continuation、stream、failure、observation 和 worker 等职责拆分；Chat 转换装配独立于各平台原生执行。各子模块之间只使用 owner 内最小可见性

### 3.3 `gateway-core` 内部 owner

`gateway-core` 内共享事实按语义 owner 划分：

| 模块 | 唯一责任 |
| --- | --- |
| `validation` | 纯值对象校验错误和文本约束，不依赖事件、执行错误或路由 |
| `identity` | Provider 身份值 `ProviderKind`，只依赖纯校验 |
| `account` | Provider 账号/credential/quota 值对象、持久化端口、候选资格与评分、等待目标计算。`scope` 持有分组、账号目录和冻结账号范围 |
| `policy` | Client API Key 准入、原始 Key 设置与客户端版本策略；只使用账号范围、Provider 身份和基础校验 |
| `metering` | 标准化 Usage、金额、费用估算与费用明细；不表示账号或开票系统 |
| `upstream` | 跨账号、Engine、Event、Error 与 Provider 共用的代理拨号端点、transport 名称、尝试传输档位、发送状态和不透明上游值 |
| `lifecycle` | 取消信号、可选执行截止与租约生命周期、连接注册与 drain 合同 |
| `middleware` | 与领域无关的类型化组合器及单次续体 |
| `engine` | [账号调度与租约准入](#智能调度)、attempt、发送/提交屏障、执行编排、具体中间件与上游适配计划、持久化调用时序 |
| `routing` | 冻结路由事实、请求计划、Provider 注册视图与只读目录合同、扩展集合身份与保活合同、运行时快照及请求设置派生 |
| `runtime` | 当前快照的发布、读取、revision 订阅与周期对账任务 |
| `settings` | 设置值及纯编译规则；由 `routing` 快照组合并冻结 |

`event` 通过 `validation` / `upstream` 使用基础值，不依赖承载原始事件的执行错误；账号值对象和
选择策略通过 `identity` / `account::scope` 使用身份与范围，不依赖路由计划。`routing` 和 `error` 的
相关公开类型通过 re-export 引用上述定义，类型所有权和 Core 内部依赖归属定义模块。架构测试约束这些叶子依赖，
并检查一级 owner 的显式 `crate` / `self` / `super` 路径与重导出形成的依赖图；它不替代 Rust 名称解析和行为测试

`routing::request_settings` 负责单次请求的设置重算，结果不发布到全局。`routing::extensions` 持有冻结集合的身份、静态目录与租约，`engine::extensions` 用弱引用查找执行计划。Runtime 的 `PreparedSet` 强持有计划，最后一个使用者退出时旧代次才释放。挂载与改写时序见[请求组合与设置](#请求组合与设置)，业务策略见[请求策略与事实](#请求策略与事实)

`ProviderRegistry` 实现只读目录端口 `ProviderCatalogPort`，构建快照无需发起推理。目录代次与配置版本独立。内置和插件平台共用[注册视图与执行路径](#独立-provider-的发布与调用)。模型来源和操作见[账号模型目录](#账号模型目录)，目录读取失败与成功返回空列表的处理见[控制面与 revision](#7-控制面与-revision)

`engine::observation` 维护单次响应的用量、费用、时间和响应 ID，负责重试前清理。协调器决定发送、提交、重试和终结顺序。响应观测与累计费用分别遵守[请求记录](#请求记录与交付)和[Client Key 结算](#client-key-限额与结算)的合同

### 3.4 前端模块职责

`frontend/src` 持有应用状态和业务交互，基础组件与主题算法由 `@codex-proxy/ui` 提供，组件目录与合同见 [UI 组件架构](https://github.com/zyycn/codex-proxy-ui/blob/main/docs/architecture.md)：

| 入口 | 职责 |
| --- | --- |
| `api/modules/` | 按业务组织请求函数，绑定生成路由、参数、返回类型及请求策略，向页面提供业务名称 |
| `api/generated/` | 从管理接口契约生成的业务类型、路由与错误目录。仅用于本地开发和构建，不提交 |
| `api/request/` | 业务侧统一从 `index.ts` 引入请求方法和类型。`contracts/` 定义请求类型并校验批量结果与错误响应，`plugins/` 负责会话恢复、重试、错误提示、错误归一化和原始／流式响应处理，页面按资源类型读取成功结果 |
| `providers/` | 注册内置 Provider 的标识、图标与账号能力。`providers/<id>/` 负责平台专属的账号导入格式、身份编辑器和连接测试上游错误解释。共享组件负责跨平台编辑协调和通用错误提示 |
| `stores/modules/`、`router/`、`plugins/` | 应用级登录与界面状态、路由和初始化；服务端数据的权威仍在后端 |
| `views/<页面>/index.vue`、`views/<页面>/components/` | 页面入口与页面内组件；多文件组件通过自己的 `index.vue` 提供界面，私有实现放在组件目录内 |
| `views/<页面>/composables/`、`views/<页面>/utils/` | 页面查询、协调及多个组件共享的流程；页面内共享的纯函数 |
| `components/*.vue`、`components/<组件>/index.vue` | 跨页面共享的单文件或多文件组件，如用量表格、健康时间线、额度窗口和模型限制编辑器；辅助计算及局部交互随组件放置 |
| `composables/` | 请求取消与过期结果隔离、分页、选择、异步动作、目录加载等共享机制 |
| `i18n/` | Vue I18n 实例、多语言资源和应用语言策略；从全局 Composer 派生 UI 库语言，不翻译用户数据或远端自由文本 |
| `utils/` | 跨页面使用的数据判断、数字／金额／时长格式化、位置校验、颜色和通用操作辅助；业务专用逻辑放回所属页面或组件 |

页面（`views/<页面>/`）和应用布局（`layout/`）采用同一套目录规则，以页面为例，目录按需创建：

```text
views/<页面>/
├── index.vue
├── components/
│   ├── SimpleCard.vue
│   └── complex-editor/
│       ├── index.vue
│       ├── EditorFields.vue
│       ├── useEditor.ts
│       └── model.ts
├── composables/
├── utils/
└── constants.ts
```

- 根目录放入口与模块级逻辑。模块已有 `constants.ts` 时复用，按主题单列的共享常量放在 `constants/<主题>.ts`
- 卡片、弹窗和页面分区统一放在 `components/`，不在根目录另按功能或厂商平行分组。实际子路由可保留子页面目录，如 `views/plugins/page/`
- 普通组件使用按职责命名的 PascalCase `.vue` 文件；需要封装一组共同维护的私有实现时，使用小写连字符目录和 `index.vue` 入口。文件长度或只有一个调用方不单独构成拆分或合并理由
- 不为整页内容再套一个目录；页面布局与独立卡片直接放在页面 `components/`。多文件组件内部优先平铺，私有子组件、composable、类型和纯函数就近放置，不机械重复 `components/composables/utils` 层级。进一步分目录应当封装独立的界面职责或生命周期
- `composables/` 保留页面查询、操作协调和跨组件共享的流程，组件自己的请求、计时器、DOM 交互及清理随组件放置；`utils/` 只放页面内共享的纯函数，组件私有计算留在组件内
- 复用范围扩大时再将代码上移到对应共享层。其他页面复用完整布局时引用布局组件，单文件组件直接引用 `.vue`，多文件组件引用 `index.vue`，不直接依赖其私有文件；独立复用的业务组件归应用级 `components/`，Provider 专属且跨页面共用的实现归 `providers/<id>/`

共享 `components/` 沿用同一规则，不增加 `account/usage/charts` 等纯分类层或组件内部的 `shared/` 层。独立复用的单文件组件直接放在共享目录，组合组件按明确职责命名；供其他组件使用的单元格、展示投影和校验函数可作为组件模块的公开能力。通知实例接线归 `plugins/notification.ts`，插件页面地址归 `router/plugin.ts`

插件页的静态资源处理与注入脚本放在 `plugins/frame/`，iframe 生命周期、宿主消息处理和布局同步归 `views/plugins/components/plugin-frame/`。展开插件菜单可提前加载宿主页面模块，悬停或键盘聚焦入口后仅预取对应实例的静态资源。目录按实例、制品摘要、修订号及资源声明在内存中复用处理结果，限制缓存项数和文本总量。目录变更时淘汰过期项，登录会话变化时清空。每次打开均需服务端复验并创建独立 iframe 和消息通道，预取不执行插件脚本

页面桥的 `client.ts` 和 `host.ts` 共用调用编号、并发限制和取消机制。操作及返回方式在 `bridge-contract.ts` 声明，由 `actions.ts` 按当前实例检查输入并调用宿主。普通结果一次交付，流式结果由页面按需拉取。切换页面时销毁会话并取消未完成的调用

宿主前端静态注册内置平台的图标、表单、筛选项和设置。宿主插件页负责安装、配置、版本切换、启停和运行状态。独立平台通过[管理扩展](api.md#122-管理扩展页面与原始-api)展示自己的账号、模型、业务记录和统计。原生业务页面无需发现插件平台或加载其目录

账号页管理分组、模型限制、并发、代理与导入任务。行操作与批量导出读取服务端返回的账号能力。各内置 Provider 注册自己的 API Key 表单，复用地址与密钥字段。OpenAI 的 OAuth 传输与逐条 token 导入归 `providers/openai/accounts`。Provider 表单持有凭据草稿与校验规则。新增时向页面提交导入文档，编辑时仅提供变更的连接配置

账号图标字段 `components/PlatformIconField.vue` 组合品牌目录与 Provider 默认图标；搜索、网格选择、键盘交互和表单状态由 UI 库的 `ZIconPicker` 管理

运行设置由同一份草稿和配置版本原子保存。表单分别保留原始值、当前草稿及回读快照，保存冲突或结果不明时按[设置更新规则](api.md#8-运行设置)核对。服务端字段错误和本地校验共用分区导航、定位与摘要。

通用和平台设置分区组合 `views/settings/components/` 中的控件，备份、定价、客户端版本及隐私规则等多文件组件各自封装私有实现。平台分区按 Provider 展示专属配置，通用分区承载提示词改写、调度、并发与排队、重试、错误保护、凭据刷新、历史保留、内置平台模型映射及安全与访问设置

全局配置和 Key 覆盖共用 `components/request-profile/index.vue` 的身份编辑流程，各 Provider 在 `providers/<id>/request-profile/` 解释自己的配置字段。定价页只编辑内置平台的价格和档位

JSON、原始字节与流式请求共用会话恢复和身份代际校验，身份变化后的迟到结果按取消处理。
续期与重放分别判断。`requestOnce` 和 `requestBatch` 等待或发起会话恢复，续期后由用户重新确认，不自动重复提交。逐项响应由 `api/request/contracts/batch.ts` 检查结构与数组提交数量，不匹配时按结果未知处理。账号连接测试通过 `requestStream` 处理 SSE 握手，成功后由消费方读取和取消。交付前失败时，请求层终止底层传输

概览页由 `useDashboard` 查询并刷新数据。主题预览通过 `views/dashboard/components/DashboardOverview.vue` 复用整页布局，两处分别传入接口响应与预览样本。指标、趋势和客户端身份卡片各自解释所需字段。
Key 创建与编辑共用 `useApiKeyEditor` 和 `ApiKeyFormModal`，`useApiKeyUse` 持有创建结果与使用操作的明文，
关闭对应弹窗或页面销毁时清除。
用量表格的列、单元格和展示投影放在 `components/usage-records-table/`，健康时间线及规则放在
`components/request-health-timeline-card/`。管理页面与 Key 用量页共用展示，各自的查询仍使用对应身份允许的 API

`useRequestState` 管理取消、请求序号与失效结果；分页按接口合同分别复用 `usePagedQuery` 或 `useStablePagedQuery`。
`useAsyncAction` 的 `loading` 是动作进行状态，调用方直接使用；接口错误由请求层提示，本地操作错误按动作配置处理。
可由草稿与保存快照比较得到的修改状态使用派生值，不另维护同步标志。
展示字段和业务资格沿用后端事实，数字与持续时长可以在前端格式化，日期与时区合同见 [API 页面时间](api.md#页面时间合同)

管理端接口在 Rust 路由处理函数上声明操作，路由与描述共用路径常量。API 层负责路径、方法、鉴权和状态码，[契约模块](../backend/crates/gateway-api/src/openapi/mod.rs)合并各入口并补充公共响应。OpenAPI 3.2.1 通过 `itemSchema` 描述每条 SSE 事件，宿主发送的 JSON 正文通过 `data.contentSchema` 描述。Core 和 Admin 的共享值类型仅在可选的 `openapi` 特性下提供 Schema，默认运行构建不引入生成工具。[Kubb 构建脚本](../frontend/build/contract.ts)从 OpenAPI 生成操作类型和路由，包括动态路径。现有 Axios 插件执行请求。Axum 测试核对路由覆盖，并在行为用例中校验请求与响应。更新操作见[开发指南](development.md#管理接口契约)

管理端使用 [Problem Details](api.md#管理响应与错误)。`gateway-admin/src/model/problem/` 按领域声明错误变体、稳定 URI、英文标题、分类和具名参数。用例返回领域错误，API 的 `IntoResponse` 负责状态、媒体类型、重试头和诊断扩展。批量失败和导入任务直接保存公开 Problem，内部原因只进入受控诊断。

[错误契约](../backend/crates/gateway-api/src/openapi/problems.rs)把同一目录展开为 OpenAPI 错误分支。前端构建从这些分支提取运行时清单，`problems:check` 按应用语言列表检查缺漏、废弃键和占位参数。类型路径按领域及末段映射到 Vue I18n，字段错误的总提示使用 `errors.validation.summary`。

`api/request/` 校验公开类型、状态、参数和字段规则，保留 `status`、`problem`、`requestId` 与 `kind`。普通失败由请求层提示一次，未识别的响应使用本地 HTTP 或网络提示。能定位到输入框的校验错误交给表单。会话恢复只处理 `/problems/auth/session-required`，`outcome: "unknown"` 禁止自动重试。查询可以保留失败状态与重试入口，本地校验、文件操作、SSE 诊断和成功响应中的业务结果仍归各自 owner

取消或已被新查询取代的请求不弹提示；后台轮询、重启探测等显式使用 `silent`，它只关闭提示，
不吞异常，也不跳过会话失效处理。
批量操作的部分成功汇总、不可逆操作的结果未知等必要业务处理先将对应请求静默，再由业务 owner 提供
一次有上下文的反馈；普通失败复用请求层翻译

## 4. 数据面请求生命周期

```mermaid
sequenceDiagram
  participant C as 客户端
  participant A as API
  participant E as Core
  participant P as Provider
  participant S as Store

  C->>A: 请求与认证
  A->>E: Operation 与客户端上下文
  E->>E: 冻结策略，生成路由计划
  E->>S: 检查 Key 预算
  E->>P: 一次尝试，按需选择账号
  P-->>E: 冷流与原始协议数据
  E->>E: 检查发送与交付边界
  E-->>A: 提交响应流
  A-->>C: JSON / SSE / WebSocket
  E->>S: 幂等费用结算
  E->>S: 异步投递请求观测
```

请求开始时冻结 `RuntimeSnapshot`、Client Key 的账号范围及账号模型政策、模型映射、Codex 客户端准入策略、Provider
候选顺序和调度策略。
运行中的请求始终使用该快照，不拼接不同版本的配置，也不在热路径查询分组关系

模型请求默认不限制总执行时长；插件显式设置的总时限从请求开始计时，Provider 的传输空闲超时独立生效。
Client Key 并发占用、账号调度槽位与请求恢复记录使用可续期租约，不把租约 TTL 当作总执行预算。
PostgreSQL 在创建请求记录时一并写入恢复租期。新请求经过初始租期的三分之一才首次续期，接管剩余租期未知的记录时立即核验。恢复记录只用于观测，续期失败不取消执行。
账号调度槽位随上游流释放。流返回错误、读到 EOF 或网关终止读取时即触发归还，费用结算与请求记录可继续完成。
Redis 并发租约丢失或无法在有效期内续期时取消请求，避免失去并发约束后继续执行

Client Key 鉴权完成后，API 从有界请求头识别客户端，按请求快照中的 OpenAI 开关和最低版本检查准入。
固定 OpenAI 端点在入口拒绝不符合要求的请求。共享入口将准入结果绑定到 OpenAI。模型目录合并前排除受限来源。
执行时保留原有候选和顺序，协调器在每次调用 Provider 前核对实际选中的平台。准入失败直接结束请求，不触发跨平台重试。
请求头优先级、远程客户端识别与错误合同见[鉴权约定](api.md#codex-客户端版本检查)

每个进入执行会话的逻辑请求使用一个模型执行 ID。一次 attempt 最多绑定一个账号，无需账号的端点保留空账号。Provider 返回冷流，Core 先确认元数据、登记尝试，再允许读取或发送。各次尝试的费用随逻辑请求累计。请求观测的持久性见[请求记录与交付](#请求记录与交付)

Core 的 [retry](../backend/crates/gateway-core/src/engine/retry.rs) 分别判定准备失败和流失败可用的恢复方式。
[coordinator](../backend/crates/gateway-core/src/engine/coordinator.rs) 提供发送、交付和剩余预算等事实，负责推进候选、执行等待和记录结果。单次读取中断后，同一会话恢复读取时沿用待重试的账号与传输约束，只等待剩余退避时间

| 恢复时需核对的事实 | 谁提供，谁裁决 |
| --- | --- |
| 发送与副作用 | Provider 单向推进 `not_sent`、`sent` 或 `ambiguous`，插件外部副作用并入同一请求。结果不明不能推定为未发送 |
| 下游交付 | API 可先交付 HTTP 保活头或 SSE 注释。Core 单独记录业务交付屏障，只有 Provider 明确标记的可替换前导保留重试资格。实际输出、未知不可替换事件或终态关闭相应窗口，事件按顺序即时交付 |
| 恢复意图 | Provider 区分终止拒绝、同账号退避及耗尽动作、可换账号和有界传输恢复。Core 结合原生续接、发送及交付状态、外部副作用、取消和剩余预算作决定。终止拒绝禁止自动重试及传输回退 |
| 同账号重试 | Provider 按失败场景提供退避参数、等待建议超限时允许的策略和耗尽动作。Core 统一判断是否超限，按请求冻结的配置选取间隔并为每个账号分别计数。同账号的瞬态错误共用次数，传输恢复独立计数 |
| 账号与预算 | Core 按前一次失败原因和实际账号变化计算故障换号次数。账号或模型额度耗尽、Provider 明确判定当前账号不支持模型时可重选，只消耗总路由尝试次数。跨 Provider 仍需满足冻结范围、能力与安全重放条件，耗尽时保留最后一次上游失败 |

等待建议超限时默认执行耗尽动作。只有 Provider 为本次失败声明 `RetryAfterLimitPolicy::UseOverloadAction`，Core 才按[过载设置](api.md#容量拒绝与重试)决定直接返回错误、尝试换号或在网关内部按间隔重试同账号。直接返回时也不为续接迁移账号绑定。错误分类本身不授予重放资格。原生续接需要保留的连接和历史由 Provider 核验

建连恢复沿 Provider 确认的故障类型处理。明确未发送的瞬时失败可先在原账号重试，确认代理入口不可达并决定换号后，只在本请求的后续选号中排除该入口。有效输出前的 WS 传输故障可按 Provider 的明确意图在原账号有界恢复，发送事实和原生状态归属保持不变。恢复信号由 API 投影给客户端，分类、等待与重放条件见[容量拒绝与重试](api.md#容量拒绝与重试)

对于退避耗尽后应交回客户端的失败，API 从明确的客户端推理请求提取轮次。Core 按 Key、逻辑线程与轮次在 Redis 保存终态标记，后续同轮请求可跳过该策略的退避。成功只清除入场时所见版本，迟到成功不能删除新失败。标记读写有界，更新失败保留原响应

生成与计数的入口、转换及平台自有操作见 [Provider 与协议边界](#5-provider-与协议边界)。WebSocket 连接的控制权与单轮执行分别持有，见[连接与上游身份](#连接与上游身份)

### 请求策略与事实

`gateway-protocol` 从当前协议正文提取 `RequestFacts`，包括工具、模态、推理、结构化输出、原生续接和生图声明。
`GenerateRequest` 在构造或替换正文时重算事实，仅改上下文不重复扫描正文；跨协议转换保留来源请求的能力约束和生图事实。
Core 将这些事实转为路由能力要求与生图权限判断，协议解析不决定是否允许请求

Responses 搜索的强制执行判定、声明选择与联网模式解析由 `gateway-protocol::openai::web_search` 统一提供。
Core 按原始协议提取搜索能力要求，Chat 的 `web_search_options` 同样参与候选筛选；Provider 校验实际目标是否支持声明的搜索选项

| 策略 | 冻结与生效时机 |
| --- | --- |
| 提示词改写 | 设置编译器按配置顺序生成规则，预览与执行共用匹配逻辑。attempt 改写完成后，协议层定位系统文本，Core 匹配规则。计数由 Provider 解开封套后应用同一规则。见[提示词改写](api.md#提示词改写) |
| 请求位置 | 运行快照仅在全局开关启用时生成覆盖，随计划进入 attempt。Provider 在选号后按代理与全局的优先级生成出站位置。见[请求位置](api.md#请求位置) |
| 隐私 | OpenAI 注册隐私策略实现，负责解释路径、正则、承载结构与账号化名。Admin 用它校验和预览，组合根把同一实现的编译端口注入 Core 快照。规则作用于单次出站副本，换号重算身份，重试从原请求重新构造。改写后的握手影响连接复用，发送前拒绝禁止重试。见[隐私策略](api.md#隐私策略) |
| Fast | Core 按所选账号、模型及实际授权分组解析。请求显式覆盖优先，换号从冻结范围重算，OpenAI 在 attempt 中间件前应用。档位变化不迁移原生续接连接 |
| 生图与协作子代理 | 权限随 Key 范围冻结。Core 在路由前和 attempt 改写后校验生图语义，普通图片输入不视为生图。API 识别 Codex 协作请求，并按同一 Key 权限投影原生目录能力。分组冲突、默认值和字段见[账号分组](api.md#6-账号分组) |

## 5. Provider 与协议边界

### 独立 Provider 的发布与调用

组合根按 `BuiltinProviders` 声明组装各平台的 `ProviderBundle`，启动时校验数据面和管理面的注册名。用量明细、汇总和外部贡献共用这份声明，无需查询实时账号或模型目录。独立平台按启用实例注册，Runtime 的[平台适配器](../backend/crates/gateway-plugin/runtime/src/adapter/provider)合并插件声明、当前账号归属和已发布目录。目录内未限定账号的模型共用实例的账号集合，显式指定账号的模型保留各自范围

Core 通过 `RuntimeSnapshot::registry()` 提供[只读注册视图](../backend/crates/gateway-core/src/routing/registry.rs)。查找平台、列举模型和匹配端点直接读取快照，无需临时调用插件。平台的注册来源决定执行器归属，客户端协议、模型名和账号材料都不能替代注册身份

同一代次内重复声明的插件平台不进入注册视图。模型查找分别保留原生能力和扩展声明，按来源账号确定实际可用能力。允许向上游透传未知模型的平台不会因此把它列为已注册模型

```mermaid
flowchart LR
  B["内置 ProviderBundle"] -->|平台和模型| V["ProviderRegistryView<br/>来源、模型能力、端点"]
  P["插件进程与 SDK"] -->|provider.register| R["Plugin Runtime"]
  S["Admin 与 Store"] -->|账号和目录版本| R
  R -->|独立平台声明| V
  V -->|匹配端点与模型| C["API 与 Core"]
  V -->|按注册来源绑定| E["ProviderRegistry<br/>本代执行器"]
  B -->|进程内执行器| E
  R -->|插件执行适配器| E
  C -->|按平台分派| E
  E -->|进程内调用| I["内置 Provider"]
  E --> A["PluginProvider"]
  A -->|provider.execute 或 provider.serve| P
  I --> F["Core 交付、计费与观测"]
  A --> F
  F -->|请求记录和账本| S
```

请求持有发布快照，执行索引通过弱引用找到同一代计划。Core 按注册来源将内置执行器和本代插件执行器绑定到[同一张执行表](../backend/crates/gateway-core/src/engine/provider.rs)。执行、重试与计价按平台查表，内置实现直接在进程内调用。插件执行计划缺失时不能交给其他执行器接管

目录更新可复用实例进程，重新冻结模型、操作、账号和价格。依赖模型的端点只在当前目录有对应操作时发布，无模型端点独立于目录。新请求读取新版本，旧流由原实例收尾。注册失败或实例撤下时，保留的 `p-平台/模型` 名称不能透传给其他平台

标准模型请求按协议、操作和特性选路。Messages 和 Codex 的专用目录只展示支持对应协议生成操作的模型和别名。自定义服务由插件声明方法、路径模板、传输方式和操作。[API](../backend/crates/gateway-api/src/data_plane/endpoints) 在固定路由未命中时查找端点，按认证快照解析目标。[Core](../backend/crates/gateway-core/src/routing/endpoints.rs) 复核匹配结果与授权范围

在同一平台内，传输方式和 HTTP 方法都相同的路径模板不能重叠。多个平台匹配同一请求时，只有各方都声明 `$model` 才允许共享。API 从 HTTP 正文或 WebSocket 握手查询串提取[客户端指定的模型](api.md#独立-provider-端点)，Core 解析所属平台。冲突只影响同时命中的路径

Core 负责客户端权限、限流、取消与结算。需要账号时，执行器复用调度、排队和租约，复核授权与凭据版本后交付账号材料。插件账号绑定的代理不可用时，跳过关联账号，不能换用默认出口。授权服务故障与账号撤权分别报告。无需账号的端点不申请账号租约。插件决定业务协议、认证和传输，可本地执行、自行联网或使用宿主服务。`host.upstream()` 负责受管连接和回收。插件自行创建的网络请求、子任务和其他副作用由插件管理

自定义端点的一次 HTTP 请求或一次 WebSocket 连接对应一个执行会话。API 持有客户端连接，Runtime 按需向插件交付上传字节或消息，并把响应和计量事实交给 Core。输入流只能消费一次，准备或传输失败都禁止自动重放

使用 `schedule` 的端点可在完成事件中指定任务 ID 和有效秒数。Runtime 确认流正常结束后，Store 将任务绑定到本次使用的账号。有效期内重复确认原账号不会续期，不能改绑到其他账号。使用 `bound` 的端点按实例、Client Key 和任务 ID 查找有效绑定，仍须通过当前授权与账号资格检查

创建任务时若要求先绑定再交付，插件将小型 HTTP 响应和绑定指令放在唯一的完成事件中。Runtime 确认 RPC 正常结束和绑定成功后，再把响应交给 Core。失败时保留已取得的计量事实，不交付该响应。宿主不回滚外部任务，也不保证客户端一定能收到响应。普通分块、下载和 WebSocket 保持流式交付

插件可在 `bound` 调用完成时[释放本次使用的绑定](../backend/crates/gateway-plugin/sdk/docs/providers.md#任务账号绑定)。Store 先核对当前启用的实例、配置版本和制品，再按原账号和读取时的行版本执行条件删除。身份失效时拒绝释放。身份有效时重复释放成功，迟到的请求不会影响后来创建的绑定。绑定按数据库时钟到期，查询立即失效，重新创建无需等待清理。宿主复用历史清理任务，按到期时间索引分批删除并跳过锁定行。任务内容和状态由插件管理

Runtime 先按平台和实际型号查询运行快照中已有的标准档覆盖价，其次取端点价目，再取模型价目。按 Token 计价时由宿主根据用量计算，插件自定价时由插件随完成事件提交美元金额。宿主应用一次倍率，Core 统一登记尝试、交付和结算，详见[执行合同](../backend/crates/gateway-plugin/sdk/docs/providers.md)

每个实例的可执行文件运行在独立进程。子进程退出时，Runtime 结束关联 RPC 和流，释放宿主持有的请求资源，其他实例可继续执行。无法确定是否已发送时不重放。进程边界隔离普通崩溃，完整信任进程共享宿主的系统权限，不提供操作系统级的资源配额或安全沙箱

### 内置 Provider 分工

- **Core**　独占路由、账号调度、重试、交付事实与结算。只读 `Operation`、能力要求、Provider 候选、稳定错误及 canonical event，不依赖 Provider SDK 类型
- **Provider**　独占 credential schema、OAuth、平台账号资格与会话归属、模型目录、额度投影、上游身份与 transport，负责协议适配、隐私规则及账号隔离
- **组合根**　从三个内置 Provider 的 `lib.rs` 取得 `ProviderBundle`，注册执行器、管理端口及后台任务

| 目录 | 职责 |
| --- | --- |
| `admin/` | 适配管理端口，投影展示合同 |
| `billing/` | 内置价目、支持档位与费用计算，管理端口和执行路径共用 |
| `credential/` | 凭据与账号级 `catalog`、`quota` 服务 |
| `profile/` | 请求身份、版本选择与官方发行资料 |
| `provider/` | 推理执行和 worker 装配 |
| `transport/` | 出站协议、上游响应采集与传输错误分类 |

OpenAI 将[候选资格](../backend/crates/providers/openai/src/credential/eligibility.rs)、[调度适配](../backend/crates/providers/openai/src/credential/selector/scheduling.rs)和[账号反馈](../backend/crates/providers/openai/src/credential/selector/feedback.rs)分开。资格判断只读取请求与账号事实，等待后由调度路径复核账号，反馈路径按凭据版本处理迟到的响应

**OpenAI MCP**

- [白名单](../backend/crates/providers/openai/src/provider/media/allowlist.rs)登记工具、连接器、套餐和校验规则。[发现与直调](../backend/crates/providers/openai/src/provider/media/policy.rs)默认拒绝未登记工具。[上传与确认](../backend/crates/providers/openai/src/provider/media/request.rs)按连接器核对分组权限
- [工具发现](../backend/crates/providers/openai/src/provider/media/discovery.rs)选中无视频授权的 Sound 账号时，先释放租约再从视频组选号，只合并各自获准的定义
- [files](../backend/crates/providers/openai/src/provider/media/files.rs) 校验文件确认及下载地址。[sound](../backend/crates/providers/openai/src/provider/media/sound.rs) 管任务归属、公共音色及生成重放。[传输层](../backend/crates/providers/openai/src/transport/client/mcp.rs)在同账号、同 MCP 会话内完成策略预检才发送

xAI 的 [transport](../backend/crates/providers/xai/src/transport/upstream_error.rs) 统一识别模型容量不足、空响应等上游信号。[失败处理](../backend/crates/providers/xai/src/provider/failure.rs)根据这些信号生成账号反馈和重试建议，选择器复核凭据版本后更新冷却状态

数据面入口位于 `gateway-api/src/data_plane`，按协议、客户端扩展和平台专属端点划分职责：

- `responses`、`chat_completions`、`messages`、`genai` 拥有各自协议入口，生成与计数共用 `generation` 的执行交付、取消传播和连接生命周期
- Responses HTTP 入口在鉴权后接收正文，上传期间由 `gateway-protocol` 索引未转义长字符串的字节范围。索引与中间件共享当前请求的正文缓冲，Core 只传递弱引用。OpenAI Provider 核对历史时，索引逐字节比对候选与最终内容，完全相同才按需计算并缓存摘要。索引失效或未命中时由 Provider 直接计算。连接池不保留索引或入站正文
- Responses 的 `receive_ms` 从进入网关计到正文接收结束，包含鉴权时间。分块 zstd 的 `decompress_ms` 统计接收期间的解压和索引处理时间，与 `receive_ms` 重叠
- SSE 与 Responses WebSocket 共用 [StreamDelivery](../backend/crates/gateway-api/src/data_plane/middleware/session.rs) 跟踪待提交批次。中间件过滤整批输出后，读取下一批前先通知 Core 放弃待交付状态。各协议独立校验结束事件和流结束信号
- `codex` 拥有客户端模型目录投影、Guardian、子代理与轮次身份解析，Responses 入口组合这些扩展；Responses 同时服务 OpenAI 与 xAI，不绑定某个 Provider
- `antigravity` 识别桌面端和 CLI 的模型发现请求，按上游声明筛选聊天和生图模型并排序；Core 提供权限范围内的目录来源，GenAI 入口保留原生模型对象并分页
- `openai` 聚合当前绑定 OpenAI Provider 的 Images、独立 Search、视频、Sound、听写与 Live 入口，通过 Core 端口调用上游能力；账号认证和上游传输仍由 Provider 拥有
- `headers` 控制数据面入站业务头和响应头的通用透传范围。`gateway-protocol/http` 定义跨协议 HTTP 规则和重试时间解析。`gateway-protocol/openai/headers` 识别 OpenAI/Codex 私有头与模型刷新提示。OpenAI Provider 用提示核对[账号模型目录](#账号模型目录)，API 仅在 [Responses 交付](api.md#openai-透传)时移除提示。`gateway-protocol/request` 汇总各协议的客户端凭据，供 API 入站和各 Provider 出站共用。入站上下文保留安装 ID，出站时由所选账号接管

### 数据面路径命名

新增内置入口时，`gateway-api` 按客户端协议注册[对外路径](api.md#3-模型数据面与模型目录)，Provider 负责选择上游地址和构造上游请求。即使只有一个 Provider 支持某项操作，也沿用客户端协议约定的路径

| 客户端如何调用 | 路径规则 | 示例 |
| --- | --- | --- |
| 使用公开 API 的兼容接口 | 保留协议规定的版本前缀和资源路径 | `/v1/audio/transcriptions`、`/v1/images/generations`、`/v1beta/models` |
| 直接调用平台专属接口 | 在平台原生路径前加 `/v1/{provider}`，只注册明确支持的路径 | `/v1/openai/backend-api/ps/mcp` |
| 按目录指定 Provider 和操作 | 使用 `/v1/providers/{provider}/` 下的[固定操作](api.md#provider-自有操作)，由目录解析操作 ID | `/v1/providers/{provider}/http/{endpoint}` |
| 调用[独立 Provider 端点](api.md#独立-provider-端点) | 插件注册的路径模板，固定路由优先 | `/v1/sample/p-team-a/jobs/{id}` |
| 使用 CPR 自有的数据面扩展 | 新增扩展使用 `/v1/cpr/` 前缀 | `/v1/cpr/link` |

已有的 `/v1/live`、`/v1/alpha/search` 和 `/v1/usage` 保持原路径。只有客户端需要兼容不同路径时才为同一操作增加别名，例如 [Live 与 Realtime](api.md#codex-live-语音通话) 共用通话入口

### 生成协议与转换

`gateway-protocol` 的 `openai/`、`anthropic/`、`genai/` 保留原生解析；
`chat_completions/{responses,messages,genai}/` 分别直接映射请求、完整响应和流事件，不借另一平台协议中转。
原生请求只匹配声明同协议能力的候选，Chat 在选号后由 Provider 直接转换到目标协议

原始入口协议独立于转换后的正文协议，转换时保留来源与原始能力事实，不能从客户端头、User-Agent 或目标正文推断转换资格。
内置转换只能从 Chat 来源调用；显式插件仍按其能力声明与中间件合同运行

Chat 的角色、公共字段结构与交付选项由 `gateway-protocol/chat_completions/request` 统一校验，目标转换器只补充可表达性与映射规则。
选路事实只读取协议声明位置，不递归解释 schema、工具参数或扩展字段

Chat 响应在 Core 的响应中间件阶段之间直接转换。通用协议转换只保留本次响应身份、增量状态及工具名称映射。
非终态前导只有在 Provider 标记可重放、且转换器确认一对一转换后仍为前导时才保留该标记。Chat 出口在同一请求内去除重试产生的重复角色帧。
正常 EOF 时刷新最后内容块并发出终态，尾部用量先于完成事件交付；错误和取消不合成成功终态，转换状态随单次流释放

API 的 `chat_completions/` 负责入口和 Chat 交付校验，复用 `generation/` 的提交、取消与终结生命周期。
Chat 的 finish 与 usage 等待执行终态确认，终结失败不得先交付成功结果。
字段合同见 [Chat Completions](api.md#chat-completions-请求)和 [Messages](api.md#messages-请求)，插件视图见 [SDK 请求中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型请求与-attempt)

### GenAI 目录与原生传输

GenAI 入口从 URL 解码模型与方法，按[账号模型目录](#账号模型目录)中的通用规则取得获准条目与可执行方法。Antigravity 提供原生对象。API 负责外层列表、分页，以及桌面端和 CLI 发现请求的筛选及排序。发现界面的过滤不改变模型详情或直接调用的授权范围

Antigravity transport 按账号项目和迁移开关选择 OAuth 通道。Cloud Code 和 AICode 各自构造请求并解析协议封套，共用冻结画像、连接池与原生 GenAI 事件处理。账号目录记录项目和已核实的推理通道，选号后沿用该版本，普通请求不重复查询实验开关。API Key 直接调用已配置的 GenAI 服务，保留公开协议，不注入 OAuth 资源身份。原生字段修补和切号追踪由对应 transport 处理。推理客户端按账号、凭据版本、代理及 UA 隔离，流式解压服从原请求的大小限制和取消

Antigravity Provider 为有会话标识的 OAuth Gemini Chat 请求在进程内暂存已完成助手轮次的签名、思考块和分块位置。普通正文与工具参数从客户端历史恢复。记录按会话亲和键、账号、凭据版本、资源服务地址、项目及推理通道、历史摘要隔离，每轮最多 256 KiB，每个 Provider 实例最多 128 轮，有效期一小时。相同历史与输出对应多个签名版本时跳过回放

生成与输入计数共用选号、中间件和释放流程。计数访问所选账号支持的原生方法，不产生生成用量或费用，也不因失败改用本地估算。方法、传输和请求字段见 [Antigravity 客户端原生生成](api.md#antigravity-客户端原生生成)

### 连接与上游身份

API 持有下游 WebSocket 的心跳、套接字和连接级取消，Core 通过中立控制端口关联根执行。单轮结束保留连接。断连则取消其正在运行的执行与仍属它的上游资源。空闲读取在下一轮执行前停止，控制帧与响应消费共用有界接收通道

OpenAI Provider 的连接池持有上游 socket。对可增量续接的 HTTP 完整历史，连接池在同一池键下按需分配有限的并行连接。分支编号仅在本机区分物理连接，历史摘要在锁外匹配，显式续接仍按逻辑身份、响应 ID 和已有位置约束查找。
精确续接接手原连接时转移归属，撤销旧控制句柄。回收先移出可复用集合，再在锁外有界关闭，物理容量随 socket 释放。心跳不延长业务空闲寿命，已失效的 reservation 不能归池。连接初始化依实际发送的首个请求确定，后续请求与已有搜索声明不兼容时按新链或原生续接分别处理

**OpenAI 身份与续接**

- 选号用原始身份，出站按请求起点的[隔离范围](api.md#关联标识隔离范围)映射。默认按 Key 与账号，可选仅 Key。[会话规则](api.md#会话标识与请求隔离)覆盖 Responses、Images、Search、媒体文件及工具
- 安装身份取决于账号和 Key 画像，独立于会话。后台请求与 Live 沿用账号安装身份
- Codex OAuth 换号时过滤未引用的旧加密推理。WS 先按完整输入算[续接摘要](api.md#历史匹配与连接续接)，后续请求照常处理
- [OAuth 连接与续接](api.md#websocket-与上游传输)按本地账号、上游用户和工作区隔离。Guardian 可按 Key、OAuth 账号及父响应 ID 取有界短期路由 Cookie。transport 核来源及路径，缺失走普通路由。Cookie 不参与选号或凭据写回

### 账号协议与字段适配

Provider 在选定账号后验证认证方式、套餐、协议和传输资格。相同的入站协议可以由不同 Provider 或账号承接，账号的凭据版本、上游身份和续接归属随本次租约固定。目录来源和原生账号资格见[账号模型目录](#账号模型目录)

| 执行路径 | 平台负责的边界 |
| --- | --- |
| OpenAI Responses | Codex OAuth 与支持 Responses 的 API Key 复用 HTTP/SSE 和 WebSocket 传输。Provider 在出站副本上应用兼容、安装身份、关联标识和隐私规则。本地选号与诊断保留原身份。SSE/WS 保留原始事件，API 负责非流式响应聚合。原生续接在所属账号和连接执行 |
| OpenAI Messages | 使用所选 API Key 的认证与 Anthropic 协议头，原生 SSE 透传并旁路采集用量和终态。输入计数由 Provider 选择原生计数或本地 tokenizer，本地路径不产生上游发送或生成费用。见 [Messages 输入计数](api.md#messages-输入计数) |
| OpenAI 平台端点 | Images、standalone Search、视频、Sound、听写与 Live 由约定该平台的入口发起。图片模型从图片请求取值，按账号模型政策检查，attempt 改写后再校验。模型无需出现在文本目录中。[视频直传与读取](api.md#视频直传与读取)由客户端直传文件。视频与 [Sound](api.md#sound-声音生成) 共用 MCP 入口。[听写](api.md#语音听写)由 API 检查表单类型和总大小，Core 通过一次性上传流交付原始表单，Provider 负责 OAuth 调度和账号画像。网关保留上游成功响应的正文和 `Content-Type`。命中依赖完整正文的中间件时，API 在冻结的请求预算内缓冲整个表单。媒体文件、Sound 任务和 Live 通话的归属由 Provider 通过[会话亲和存储](#原生续接与会话亲和)共享。见 [Provider 自有操作](api.md#provider-自有操作) |
| xAI Responses | HTTP/SSE 保留原始响应，由 Provider 旁路提取用量、费用及时间。Chat 从原始事件直接转换。认证、会话、TLS 与出站协议由 xAI transport 处理，原生续接见[原生续接与会话亲和](#原生续接与会话亲和) |

API 与 `gateway-protocol/http` 分别持有入站业务头和通用 HTTP 规则，Provider 解释上游身份、下游环境及兼容条件。OpenAI 的 `compat` 模块处理有依据的客户端适配和上游缺陷补偿，不持有连接或会话。临时补偿须注明依据、范围和移除条件

- 影响传输选择或历史匹配的请求兼容规则在选号后、传输分流前执行。仅影响上游编码的规则由 HTTP 和 WebSocket 共用，在生成出站正文时执行。原生 WebSocket 先匹配历史，出站插件接收已兼容的完整帧，见[正文兼容](api.md#正文兼容)
- WebSocket 生成期间的中断策略按所选协议和最终上游端点判断。传输层在请求写入后把策略和控制通道一起绑定到本次尝试，API 按已交付的响应 ID 与绑定快照转发中断或回送拒绝事件。换号后按新绑定处理，见[消息转发与中断](api.md#消息转发与中断)

Provider 拥有请求画像的默认值、校验、官方资料和 UA 生成。PostgreSQL 保存管理员及 Key 的选择，Core 冻结不透明画像，执行会话复用首次解析结果。批量更新 Key 时，Admin 把独立的 `installationSeed` 交给唯一声明该能力的 Provider（当前为 OpenAI），由它在行锁内逐把合并原有画像。

选择透传时，Provider 保留入站客户端身份头，缺失时不补发。账号凭据、安装身份和会话隔离沿用各自的处理规则。后台账号操作使用全局画像，全局透传时使用平台默认画像。同一请求的重试保留请求画像。官方资料的版本缓存可重建，后台更新不修改用户选择。字段及优先级见 [Provider 客户端身份](api.md#provider-客户端身份)

### Codex 原生生图与认证

管理端导出的 Codex 配置声明由网关托管上游认证。客户端据此识别原生生图工具。API 校验 Client Key 并剥离客户端能力标记，Provider 用所选账号认证。实际生图仍受冻结的分组权限、模型和账号资格约束

客户端到网关、网关到上游的传输分别选择。上游消息大小和失败预算由 OpenAI 维护，必要时通过客户端恢复信号要求完整重放。API 在成功写出终态、完成结算且入站队列空闲后才按要求关闭下游连接。接入配置见[生图和 WebSocket](../deploy/README.md#生图和-websocket)

## 6. 路由、账号范围与 continuation

Client Key 与账号分组形成授权范围：

- 普通 Client Key 没有分组关联表示 `AllAccounts`，只授权内置账号。独立平台的账号和模型须由显式绑定的启用分组授权。无模型且无需账号的端点仍受 Key 鉴权、并发、频率和预算约束
- 有关联时冻结各启用绑定分组的成员和模型规则。每个模型分别取允许它的组内账号并集，再叠加账号自身模型限制。选号、重试和目录展示共用这一范围
- 已绑定分组为空或全部禁用时得到空池，绝不回退为全部账号
- [分组功能权限](api.md#分组功能权限)随请求冻结。入口和 Provider 按所需功能逐项筛选启用分组，模型限制、Fast 和重试沿用筛选后的范围。历史记录保留原始绑定。听写、无模型的 MCP 和文件操作只按账号范围与功能资格选号，绑定了模型的文件和 Live 通话还需通过模型限制
- 分组可以包含多个 Provider，账号也可以属于多个分组

互联共享 Key 必须显式绑定分组，删除最后一个绑定后保持空池。只读共享复核的当前状态见 [CPR 互联观测](#cpr-互联观测)

[Admin](../backend/crates/gateway-admin/src/use_case/settings.rs) 从独立平台限定名反向查找整条别名链。原生设置只读写其余映射，提交时合并保留项并复核版本。[插件公开服务](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#公开服务)读写完整映射。映射归属不依赖实例当前是否在线

Core 从映射后的模型确定 Provider 归属，再叠加操作能力、账号授权和请求约束。已知模型只使用声明它的 Provider，同名候选按稳定顺序处理。未被目录识别的模型只有一个可透传候选时才交上游验证。推理档位按 Provider 声明的分组成员与来源账号解析，先确定目标型号，再对该目标检查权限

`AccountModelAccess` 定义管理员模型政策的精确匹配，`FrozenAccountScope` 随配置冻结。Provider 在评分、亲和及租约前按目标型号、账号启停、凭据、额度及有效冷却复核资格。重试沿用同一授权范围。账号上限为无限时仍取得在途租约并执行其他准入规则。原生目录、适配器及账号显式放行的边界见[账号模型目录](#账号模型目录)

OpenAI 可按结构化上游拒绝对账号、凭据版本和模型限时冷却。单模型冷却不冻结整号，不改管理员政策，不放宽本次失败的重放约束。原生目录资格与模型冷却由 Provider 针对原生执行应用，固定账号诊断与受管适配器有各自的资格合同。见[容量拒绝与重试](api.md#容量拒绝与重试)

### 智能调度

OpenAI、xAI 和 Antigravity 共用 Core 的 [`engine::scheduling`](../backend/crates/gateway-core/src/engine/scheduling/mod.rs)。Provider 通过 `ScheduleAdapter` 提供平台事实和准入前后的检查。Core 负责选号、等待、申请租约和冲突重选

1. **候选**　Provider 按冻结的授权范围读取账号快照，提供模型资格、冷却、会话绑定、固定归属与迁移条件。Core 先应用硬约束，命中调度绑定时才批量投影本轮候选
2. **决策**　Runtime 在编译策略计划时拒绝范围重叠的调度绑定，执行时将唯一匹配实例的[调度决定](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#账号调度)转换为 Core 类型。Core 整组校验排除、延迟与评分规则。未命中绑定或插件返回有效委托时，由 `AccountSelector` 先处理亲和命中，再按插件评分与内置策略选取当前可用候选。评分不改变等待目标。显式选号可覆盖偏好，仍须遵守固定归属。调度故障直接终止选号，不转交内置策略或后续插件。三个平台统一返回禁止重试的本地错误，防止路由换平台绕过调度决定
3. **准入**　Provider 准备所选账号的材料。Core 复核准入版本和队位，经租约端口申请名额。发生争用时标记本轮繁忙并重新评估，可等待时按[并发等待](#并发等待)复查。等待人数只影响选队
4. **提交**　取得租约后，Core 持有守卫，Provider 按需复核凭据并认领会话。遇可重选冲突，Core 等租约释放后重读快照。成功才把平台结果、租约守卫和等待耗时交给调用方

Store 将调度配置与 revision 原子保存。立即选号、等待队列及诊断共用 `AccountSelectionPolicy`。插件排除只影响本轮选择和等待，延迟可跨同次尝试的多轮评估生效。两者均不改账号状态或全局权重

内置 Provider 按冻结范围读取账号摘要，重选时仍复核实时状态。凭据版本不覆盖账号启停、额度与代理变化，Store 不按凭据版本跨请求缓存候选。调度只读取生效的代理位置，管理详情仍可查看上次探测结果。Store 按批读取冷却和租约信号，空批次不逐账号查键。评分只使用未过期的租约，最终容量仍由准入脚本原子裁决

内置账号的个人与分组排班按部署时区取并集。插件账号使用分组授权，不受内置排班限制。未排班账号正常参与，已排班但不在班的账号停止接新会话。旧会话是否保留按策略判断，增量续接仍不能迁出原账号。Provider 从账号级周窗口提取用量，按 Core 的规则累计当日消耗，进度与额度观测一起保存。账号列表和选号共用[排班规则](api.md#每日排班)，按部署时区判断观测是否属于当天

Provider 提供有时效的额度窗口及健康反馈，Core 综合当前并发、同模型近期负载和各项权重。互联观测仅在本地有新鲜、充分的额度证据时影响评分，不触发远端查询或改写冷却。具体公式与配置范围见[智能调度](api.md#智能调度)

额度调度在最高可用权重层内按重置时间排序。启用时间容差时，Core 以最早有效重置为基准分组，在组内复用负载分并比较对应窗口的剩余额度。Provider 提供各窗口的剩余比例，计划用卡只提前周窗口的时间。多窗口加权分不折算成时间

`AccountFeedbackStats` 对同一 attempt 只在首次确认上游已发送时计数。选号读取进程内滚动窗口。单机后台合并快照到 Redis，重启恢复仍在窗口内的数据。集群每秒按实例、账号、模型与秒桶提交累计量的增量，重复发布同一批次不会重复累计。本机写回后，只有版本连续递增才能复用已知的其他实例计数。读取端分批重读发生变化的桶，包含迟到的更新。进程重启后从共享桶读取其他实例的计数，不回放旧实例的快照。快照失败不阻断选号。并发与排队的实际裁决见[并发等待](#并发等待)

### 原生续接与会话亲和

原生续接和账号亲和处理两种不同的归属。原生续接固定创建响应的 Client Key、Provider 和账号，连接内状态还固定所属 socket。亲和是在当前资格范围内为逻辑会话选择账号，不能把增量历史转交给新账号

- **原生续接**。OpenAI 核对响应 ID、原连接及其消息大小限制。可证明上一轮前缀相同的完整历史可由独占连接发送增量，只保存响应 ID、项数与绑定请求属性的摘要。前缀无法证明时仍有完整输入可作安全回退。xAI 的续接保存账号与上游 session ID，不持有历史正文
- **完整重放**。连接内状态丢失、帧超限或需要脱离当前归属时，Provider 按恢复合同交回客户端，由客户端提交完整历史。允许为重放迁移绑定时，Provider 通过同一调度流程取得并释放替代租约，不能发送本轮增量。不可确认发送结果时仍须遵守[数据面请求生命周期](#4-数据面请求生命周期)的重放屏障
- **绑定提交**。Core 冻结保留时长、偏好、账号失效时的迁移策略及严格等待策略。Provider 从协议事实提取隔离后的会话键，Store 按 Provider 和不透明键版本化保存。取得租约后、发送前原子认领或迁移，冲突先释放租约再重读。已准入旧请求完成不能改回绑定
- **缓存偏好**。OpenAI 和 xAI 从对话开头推算的账号偏好，以及 OpenAI 的 `prompt_cache_key`，只参与选号。它们不触发禁止迁移，也不能证明请求有权沿用已下班的账号。Provider 单独确认会话归属，供排班和插件调度使用
- **原账号失效**。禁止迁移时，内置 Provider 在选号前核对绑定账号的启用状态和凭据状态。候选列表缺少原账号时通过账号存储确认，避免把模型、授权或排班过滤误判为删除。确认失效后终止请求，不改写绑定或自动重放
- **文件与通话**。OpenAI 创建资源时按亲和策略选号，再将创建 Key 标识、账号和 OAuth 身份摘要绑定到资源。Redis 按资源类型和 ID 的摘要隔离记录，续期与更新校验原版本。文件确认只更新下载地址摘要，保留准入时的到期时间。Live 事件连接使用独立短租约，续租和释放均校验占用令牌，旧连接不能释放新连接
- **轮询与分流**。使用分配游标的内置轮询按 Key 和 Provider 隔离，成功准入才推进。需要认领会话时与绑定原子提交。固定账号、亲和命中和保留主绑定的临时分流不消耗新的轮询位置

OpenAI 解释根线程、后代及 Images 轮次关系。严格亲和下后代跟随主账号，繁忙时可等待。若主账号缺少原生 Images 资格，可从授权池借用合格账号并按版本续期原绑定。轮次记录只保存不透明会话键与调度权限，未知轮次不推测归属。Messages 的显式会话身份使用独立命名空间。对话内容派生的亲和不建立原生续接归属。绑定读取失败是否可按普通调度继续，依亲和来源和严格模式而定

Antigravity 按 GenAI 或 Chat 的显式会话身份、Key 与模型隔离绑定。xAI 从自己的请求身份派生模型级亲和键。Provider 分别决定如何识别明确换号并处理上游身份，Core 对所有路径复核当前获准范围。模式行为见[账号亲和与换号](api.md#账号亲和与换号)，客户端重放合同见[额度耗尽与续写](api.md#额度耗尽与续写)

#### 跨节点复用原连接

客户端第一轮请求到达 Gateway A，下一轮到达 Gateway B。若 OpenAI 续接依赖 A 持有的上游 WebSocket，B 只委托 A 在原连接上传输数据。本轮鉴权、选号、准入、计费和交付仍由 B 负责，负载均衡器无需保持会话黏性

```mermaid
sequenceDiagram
  participant C as 客户端
  participant B as Gateway B
  participant R as Redis
  participant A as Gateway A
  participant U as 上游
  C->>A: 第一轮请求
  A->>U: 建立并持有 WebSocket
  A->>R: 登记连接归属和代次
  U-->>A: 第一轮响应
  A-->>C: 返回响应 ID
  C->>B: 携带上一轮响应 ID
  B->>R: 查询连接归属和 A 的直连地址
  B->>A: 建立中继通道（CPR 或网格提供双向 TLS）
  B->>R: 写入一次性授权
  B->>A: 委托本轮传输
  A->>R: 核对连接代次并核销授权
  A->>U: 在原连接发送
  U-->>A: 响应事件
  A-->>B: 回传事件
  B-->>C: 交付本轮响应
```

默认由 Host 执行双向 TLS 握手。显式选择[网格模式](../deploy/cluster.md#gateway-中继加密模式)时，部署方通过服务网格提供加密和双方身份验证。两种模式下，持有端的 Host 都核对部署、来源、目标、请求和连接代次，核销一次性授权后才启动通道保活。Provider 复核 Client Key、账号、出口、会话与握手约束。API Key 账号绑定凭据版本，OAuth 账号绑定实际身份，写回 Cookie 不改变连接归属

原生模式下，Host 将通过校验的证书和信任根一起切换，只影响新连接。当前证书链失效时暂停新建中继连接和地址登记。[换证后的对端探活](../deploy/cluster.md#原生中继证书轮换)向最近委托过的对端之一发起完整握手并检查实例应答

[手动探测](api.md#中继探测)由当前 Gateway 发起。Admin 校验目标实例 ID 并限制本机并发，Host 每次都从 Redis 实例目录查询目标地址。原生模式复用换证探活，网格模式由接收端核对部署、目标和两端登记，再回传随机挑战与自身实例 ID。探测不创建或核销委托，不执行上游请求，也不参与本机就绪判断

A 不能把委托转发给第三个实例。原连接丢失时，只有增量输入的客户端可能需要重新提交完整历史。无法确认上游是否收到请求时，网关禁止自动重发增量

### 并发等待

配置版本、Key 预算和候选账号的 PostgreSQL 预检分别限制积压，每个进程每类最多同时处理 1,024 次读取。达到上限时，新读取立即返回对应的存储不可用错误。一次读取超时后，先等同类在途读取结束，再放行一次真实读取。该读取在时限内返回后恢复并发，取消后由下一次读取接手。单个 Key 开启费用窗口时的行锁等待不触发这项保护，续租、释放与费用结算也不占用预检名额

Core `concurrency` 提供有界队列、优先级及同级 FIFO 唤醒，独立于账号、路由和执行会话。账号策略只引用等待配置。执行准入与账号调度分别按 Key 和账号隔离队列

Store 装配时选定租约脚本。两种部署统一由 Redis 原子裁决并发、RPM 和租约过期

| 部署 | 排队与租约 | 队位统计 |
| --- | --- | --- |
| 单机 | 进程内排队，申请与续期省略共享队列参数。释放 Key 名额仅需一次 `ZREM` | 汇总 Key 和账号队位 |
| 集群 | Redis 维护全局次序、优先级、有效期及重试资格。Key、普通账号、Guardian 各限 1,024 个队位。正文留在接收节点，失联队位到期释放，不重放请求 | 按 Redis 时钟统计未过期队位 |

查询按统一时钟规则读取有效租约，不分配队位、唤醒请求或清理过期项。Admin 按调用身份区分[实时队列](api.md#实时队列)的查询范围。原生请求先批量核对账号归属，只读取内置账号的计数。Key 名额由所有平台共享，受信插件可通过 [SDK](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#实时队列)查询完整计数

账号并发明细由 Redis 租约关联的最小入口事实投影，不读取请求历史。事实与租约原子创建，按 fencing 校验续期和释放；管理端只对普通池做有界分页读取

新取得的 Key 和账号租约按申请时的有效期扣除等待回包的耗时，按剩余租期安排首次续期。首租覆盖执行截止且请求会在正常续期间隔内结束时无需启动续期任务。接管租龄未知的租约仍立即核验

单机启动时根据 PostgreSQL 恢复 Key 的近期请求和运行租约。恢复 RPM 时跳过未取得 Key 租约的限流记录，保留通过 Key 准入后在账号队列超时的请求。若观测仍显示运行中，但同一 Key 和请求 ID 已有终结费用事件，包括零费用，保留窗口内的 RPM 计数，跳过该请求的并发占用。多节点启动不回放其他实例的准入状态

Store 监督本进程普通池与审批池的账号租约释放任务。申请已发出但调用方取消等待时，后台接收 Redis 回包，按本次租约标识和 fencing token 释放已取得的名额。停机时拒绝新申请、取消持有请求并停止续期，在 2 秒预算内等待已发出申请的登记及租约释放，不等待模型生成结束，也不清理其他实例的租约。异常退出或清理失败时仍由 TTL 回收

新请求不能占用同级或更高优先级等待者的名额。集群按队位顺序分配空位，每释放一个名额，通过 Redis 发布订阅通知对应的等待者复核。多个名额同时可用时，排在前面的请求可以并行复核。实际准入时再次核对队位和空位，Key 和账号还要分别核对剩余 RPM。例如有两个等待者、三个空位且 RPM 充足，新请求最多能使用一个空位

**排队复核**　Key 等待期间监听取消，结束或取消由 Drop 释放队位。只在排队时启动定时复核

接收节点用同一单调时钟计算插件延迟、复查时刻和剩余等待预算。网关的 Tokio 运行时须启用时间驱动。在 Tokio 运行时外，Core 通过 `futures_timer` 唤醒等待者

| 对象 | 复核策略 |
| --- | --- |
| 队首及可重试请求 | 每 100 ms 查容量，覆盖租约到期和通知丢失 |
| 集群其他等待者 | 每 500 ms 查队位，失联 5 秒可回收。租约、队位与 RPM 用 Redis 时间，剩余预算用客户端单调时钟 |
| 单机非队首 | 仅需复核会话绑定或跨账号容量时定时重查 |
| OpenAI 固定归属或严格亲和 | 仅排队目标与绑定一致时单查资格、容量、目录及冷却。迁移、资格变化或出现空位即重评全池 |
| 可跨账号调度 | 每轮重评全池。展开后再观测完整容量并做发送前准入，策略插件仍取完整候选。重查不增加 attempt |
| [调度插件按账号延迟](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#账号调度) | 接收节点按请求、attempt、Provider 和账号记录延迟。允许分流时按可选范围内最早到期时间提前复查，必须跟随时只看目标账号。沿用原队位、等待预算和 Redis 准入条件 |

**计数与超时**

- Key 成功准入才计 RPM，入队前及准入后查金额。账号启用 RPM 时，Store 用同一 Lua 脚本检查并发和过去 60 秒请求数，按新租约 ID 计次。重试获新租约另计，续租和释放只改并发，未获租约不计
- 并发或 RPM 满均按容量等待。严格亲和的后代线程可等根线程恢复或迁移，权限、额度及冷却仍须满足
- Key 与账号从各自首次入队计时，均受请求期限约束。重选、换 Provider 及重试共用账号预算
- 账号队满或超时后先释放队位。允许换号且配置开启时可再选一次立即可用账号。Core 复核队位并申请租约，Provider 复核账号资格和会话归属。OpenAI 严格亲和取租约后按当前绑定版本提交迁移
- OpenAI 原生续写排队超时，Core 按换号预算排除原账号。Provider 只试立即准入，成功则释放租约并要求客户端重发完整历史，不跨账号转发增量
- 队满或超时仅属本地容量拒绝，不反馈上游限流或触发 Provider 故障熔断

单个账号队位已满时可按排序尝试其他候选。同一类账号的全局队位耗尽时停止逐个申请队位，不影响直接使用空闲名额或其他容量池

#### Guardian 独立并发

Core 定义容量池、上限与等待合同。OpenAI 在选号前识别 Guardian 并选择普通池或审批池，原生执行和受管适配器使用同一分类。其他协议的同名字段不能启用审批池，attempt 改写不追溯更换租约

Store 按账号与池分别进行原子准入、续期和释放。负载评分、容量观测、租约与等待队列使用同一池。两个池共享同一账号的 RPM，各自按 FIFO 排队，等待者须在重新选号及取得租约前复核队位资格。取消和超时释放队位。审批池关闭时回到普通池，Key 层准入始终生效。配置与限额见[并发与排队](api.md#并发与排队)

### Client Key 限额与结算

Admin 管理限额，Core 控制准入与结算时序，Store 持有费用窗口及请求级账本。金额、RPM 和并发按 Key 跨账号与 Provider 合计。Responses WebSocket 每轮重新鉴权并独立准入，空闲连接不占名额。独立 Provider 的自定义 WebSocket 端点按连接准入。内部重试沿用同一 Key 名额，账号并发与 RPM 另行裁决

准入按已确认费用判断，不预占在途请求的未来费用。日历窗口按部署时区划分，已打开窗口保留 UTC 边界。人工重置、对齐或插件显式窗口操作与结算共享 Key 锁序及账本，保留费用事件，按完成时间归属。重置不推进配置 revision。插件操作还须在事务内复核实例版本。字段与窗口规则见 [Client Key 限额与调度](api.md#限额与调度)和 [SDK 预算接口](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#client-key-预算)

完成、失败、取消和断连走同一清理路径，按请求 ID 幂等登记各 attempt 已取得的费用。Provider 报告的 USD 优先，否则使用冻结价格估算。缺少可计算金额的尝试按零累计，不能据此推断上游免费。发送事实决定能否重放，不能证明实际费用。终结 future 由会话持有，交付等待被取消后由后续驱动或 detached finalizer 接续，再释放准入

Core 在等待发送状态写入前，先同步采集同一有效事件中已取得的用量和费用。独立 Provider 的终态已通过校验、仍在等待 RPC 结束或账号绑定时，Runtime 将计量事实保留在当前尝试中。若此时取消或超时，Core 在中断收尾时取回该次计量。成功响应仍按原交付条件发送，计量本身不代表客户端已收到响应，也不改变重试条件

Redis 准入和续租以毫秒为单位。Key 的剩余租期不足 1 毫秒时，Store 在执行脚本前拒绝操作，避免返回已到期的并发名额

单机模式下 Store 接管费用即可返回，受监督的 writer 按 Key 小批量写入 PostgreSQL。失败或提交结果未知时保留待结算费用并按请求 ID 重试。准入通过同一读取快照避免与待写队列重复计数。数据库或队列不可用时拒绝新计费请求，已准入请求仍可提交收尾费用。关闭排空时，某个 Key 写入失败后，剩余时间用于处理其他 Key。未落库费用仍可能随进程退出丢失

集群在发送前向 `client_api_key_pending_charges` 登记请求 ID，按尝试序号保存观测时间和已知金额。Gateway 先持久化每个请求的终结时间和总金额，再按 Key 结算。首笔立即提交，同一 Gateway 上等待同一 Key 的后续请求每批最多 32 笔，分别等待事务结果。费用事件、窗口累计与移除对应登记在同一事务生效。各副本在同一数据库快照中按窗口合计已入账和已终结待结算的金额，排除本机队列内同一请求

对已启用、无金额与有效期限制且日周窗口均覆盖当前时间的 Key，Store 在同一条 SQL 内复核预算并按配置版本登记。其他 Key 先检查有效期、窗口和已确认费用，通过后再按版本登记。登记冲突或存储不可用时不发送

集群中的 Gateway 和插件 CLI 每 10 秒为本进程的活跃请求续租，登记租约为 30 秒。续租独立于费用写入，单个 Key 的结算退避不阻塞其他请求续租。插件 CLI 随命令启动和停止续租

登记写入超时或被取消后，数据库仍可能完成插入。只有原进程保留了取消记录，且登记没有尝试、终结事实和待核对标记时，对账任务才会回收这条登记。取消记录独立限量，进程退出或记录超限时沿用过期核对流程

过期登记由 Gateway 恢复。Gateway 领取已有终结记录的请求，按原请求 ID 幂等结算。缺少终结事实的过期请求进入待核对状态，不自动重发模型请求

账本按准入时的 Key ID 结算，删除 Key 后已开始请求仍可按已打开窗口收尾。清理观测记录不会重置金额，历史请求明细不能替代账本。定价及实际费用来源见[模型价格与费用快照](#模型价格与费用快照)

### 用量维护服务

Admin 定义明细扫描、完整分组统计、用量维护与纯计价合同，Provider 复用原生 Token 计价公式，Runtime 传递可信调用身份。插件负责报表、外部格式、来源映射、去重、调整历史、目标选择和跨调用流程

原生管理与 Key 自助的用量筛选、详情和诊断端口固定查询内置平台，不接受调用者指定范围。Store 在分页、计数和聚合前限定来源，关联的账号资料取自 `builtin_provider_accounts`，诊断和重放证据独立核对归属。未关联请求的系统事件沿用组件及字段校验。账号路由快照、准入与 Key 结算保留各自的全平台职责。原生管理与插件查询共享底表，使用独立端口

插件用量服务用 [`ProviderScope`](../backend/crates/gateway-admin/src/model/usage_data/query.rs) 区分内置平台、插件实例、指定平台和全平台。宿主按[查询入口](api.md#用量查询范围)确定范围。插件未指定时，宿主按清单和调用实例选择默认值。声明 Provider 能力的插件默认查本实例，其他插件默认查全平台。[完整信任](plugins.md#完整信任)的插件可显式选择任一范围

明细直接维护 `model_requests` 的终态记录，通过统计失效触发器更新投影。计价快照在维护后清空，Key 结算账本保持独立

聚合贡献由调用方管理，保存在 `request_analytics_1h` 的 `usage_contribution` 集合，桶重建和版本重建都会保留。Store 在同一快照按已有维度和归属时间合并贡献。贡献缺少实例与业务操作，按这两项筛选时不计入

Store 在单次事务内完成有限批量读写和普通审计，复用观测连接与执行预算。原生统计结果遵守各自数值类型，越界返回错误，不自动修正插件数据。调用合同与时间归属见 [SDK 用量查询、维护与计价](../backend/crates/gateway-plugin/sdk/docs/usage-data.md)

完整读取在同一只读快照中持有数据库游标，Store 按需交付有界批次，预算覆盖 SQL 和消费等待。
分组统计复用互斥汇总桶与边界窄事实。按实例筛选或按业务操作筛选、分组时，改用保留这些字段的窄事实。路由分组使用请求时保存的分组 ID，总计独立去重。
Runtime 在父调用资源表中持有读取句柄并传播取消，SDK 保留中断等待时的在途读取。
正常完成在事务收尾后确认，提前关闭、错误和父调用结束均释放读取资源

### 模型价格与费用快照

Provider 是内置价目、服务档位、模态和工具费规则的唯一 owner；Core metering 定义中立价格覆盖与
精确金额运算。Admin 管理人工覆盖与手动同步，Host `pricing` 适配固定的 models.dev HTTPS 来源，
由组合根注入 Admin 的 `PricingSource` 端口。Host 解析来源的单价、上下文梯度与音频计价信息。
Admin 按消费方 Provider 声明的参考模型、长上下文阈值和音频计价条件生成同步预览。
Store 负责来源层、人工层与审计的事务持久化。
原生管理接口只返回内置平台的价目，更新仅修改选中的平台和模型，同步保留人工项。HTTP 合同与价格边界见[模型定价 API](api.md#模型定价)

各内置 Provider 的私有 `billing` 模块按 `catalog` 与 `calculate` 分离价目和计算，模态专属逻辑按需拆分。
计价只消费显式传入的模型、用量、档位和冻结价格，不依赖 Provider 内的执行、传输或凭据服务。
Provider 的额度服务查询账号额度，执行路径从上游响应采集用量。两者独立于本地计价

编译 RuntimeSnapshot 时合并同步与人工配置，Provider 缺省项仍由其内置表解释。不可变价格集合经
Arc 随 RoutingPlan 冻结并进入所有 attempt，不在推理请求中读取数据库、Redis 或外部价目，也不复制
整份价目。Provider 按当前 attempt 实际发送的上游模型查价，响应声明的模型只作观测，费用明细复用同一口径；
内置 Provider 的自定义倍率只作用于本地计算费用，上游报告金额不变。[独立 Provider](#独立-provider-的发布与调用) 的计价由 Runtime 处理

终态观测将本地费用拆分、有效单价和倍率写入版本化快照。查询优先展示快照，缺少快照时仅在按内置规则核算的总额与记录一致时补充拆分。
Client Key 账本按同一费用幂等结算，独立于请求明细写入

## 7. 控制面与 revision

```text
HTTP validation
  -> Admin use case
  -> Provider prepare/verify when needed
  -> PostgreSQL transaction + audit
  -> invalidate affected Provider-derived facts when needed
  -> publish committed runtime snapshot
  -> best-effort observations when needed
```

会改变路由快照或安全配置的 mutation 在同一 PostgreSQL 事务中提交业务事实、推进内部
`config_revision` 并写入脱敏审计。账号、分组等响应中的 `configRevision` 表示已提交配置，
不构成所有写入的统一前置条件。Store 记录最近一次运行设置写入的发布版本，整体替换时在事务内检查草稿读取后是否发生设置写入。
插件、代理等资源使用各自的 `revision` / `expectedRevision`，不能与全局版本混用

Admin 定义账号的分组、启停、权重、并发、代理与模型政策，Provider 解释凭据。账号编辑、导入与首次授权可在同一事务提交账号设置和凭据。未指定的设置在重新授权或后台刷新时保留。单改模型政策推进配置版本，凭据版本保持独立。分组展示查询失败不阻止已提交版本发布

账号变更提交后，Admin 的 [publication](../backend/crates/gateway-admin/src/use_case/publication.rs) 协调平台与互联缓存失效及快照发布。跨平台批量设置先逐平台处理失效，再统一发布一次。凭据用例按需发起额度观测，观测失败不回滚已提交的变更

Client Key 的分页游标由 API 编解码。[Admin 模型](../backend/crates/gateway-admin/src/model/client_keys.rs)校验排序字段与游标值的组合，用例核对查询排序。Store 复用同一组类型和校验规则，负责数据库排序、同值时的 ID 顺序与空值位置

人工备份创建与删除不推进配置 revision，Store 在同一事务提交任务状态与审计，Worker 只接手已提交任务

运行设置的共同管理值由 Admin 定义，读取结果与替换命令显式组合这些值，各自持有版本和 Provider 画像的读写语义。
Core 只持有请求所需设置与策略约束；Store 负责 SQL 解码、密钥隔离和事务，API 负责 wire 类型与展示。
HTTP 与插件的平铺合同独立于宿主内部组合，SDK 从宿主声明生成，不手工维护第二份字段来源

额度、cooldown、目录 generation、请求统计和自动 credential refresh 属于运行时观测，不推进全局
revision；credential 轮换只推进账号自己的 `credential_revision`。Redis 通知用于缩短收敛延迟，
PostgreSQL 周期对账才是正确性基础。集群还在入口、WebSocket 新轮次及准入路径复核持久版本，无法确认已有授权或策略仍适用时阻止发送。组合根显式启用版本复核，独立于队列和计费实现。同一进程并发复核时，只共享在本次复核开始后才发起的数据库读取，不按固定时长缓存授权结果

集群在 Key 入队前使用预算查询同一快照中的配置版本完成本次复核。排队结束后重新读取版本，发送前的计费登记和每次尝试各自校验版本。旧请求无法继续使用已冻结的配置时，按[配置暂不可用](api.md#响应标识与错误头)拒绝本次执行

同一 publisher 的管理提交、订阅通知与周期对账共享编译到发布/暂停的临界区，避免旧结果覆盖新授权或
晚到的失败暂停新快照；请求读取不等待刷新锁。对账仍允许持久 revision 回退，不能只比较版本大小。
配置不可确认时暂停新请求；仅目录 generation 变化且编译失败时继续使用旧快照，留待下次对账。
同一扩展集合内，单个 Provider 目录读取失败保留上次成功的模型、能力和来源账号事实，
新账号授权仍按当前配置发布，后续目录 generation 变化或刷新成功后更新模型事实。
成功返回空目录表示模型撤回，移除 Provider 或切换扩展集合时不复用旧归属

### 后台账号导入

PostgreSQL 按管理员和提交 ID 保存导入任务、输入摘要、归属、执行代次、停止请求和条目进度。同一管理员可以通过任一 Gateway 查询进度或请求停止。原始输入只由接收进程短时持有，该进程按条目调用 Provider 凭据端口。账号写入与对应条目成功结果一起提交

完成或跳过即释放条目原文，终态记录限时、限量保留。停止只跳过尚未执行的输入，Host 关闭时停止接收并有界等待已开始条目。任务归属、结果与重启语义见[后台导入任务](api.md#后台导入任务)

### 登录与查询身份

AuthService 从校验后的凭据确定管理员或 Key 身份。Redis 持有逻辑会话、凭据摘要和有限的续期重试材料。管理员访问与续期凭据属于同一会话，轮换时原子比较并替换，短窗口重试返回同一代凭据。撤销、过期的会话不能由旧 Cookie 恢复。Key 会话按固定期限保存，每次恢复重查 Key 的启用状态和有效期

管理员密码更新由 Store 对旧哈希作条件写入并在同一事务审计。会话绑定从加盐密码哈希派生的指纹，恢复时与 PostgreSQL 当前事实核对，改密后的失效不依赖逐个删除 Redis 键

`KeyUsageService` 从服务端会话或数据面认证身份确定唯一的 Key。自助页和单 Key 统计只统计内置平台的调用。密钥列表、重置预览、额度概览与数据面额度查询共用跨平台账本。读取这些数据不会触发推理准入或开启预算窗口。客户端配置按需读取该身份绑定的 Key 明文，普通用量响应不包含密钥。见[自助用量](api.md#key-用量与客户端配置)和[数据面额度](api.md#api-key-额度查询)

## 8. 状态所有权

恢复能力取决于接管、持久化及回查保证

| 状态 | 语义与执行所有者 | 存放位置 | 失效或退出后的处理 |
| --- | --- | --- | --- |
| 账号、credential、分组、Client Key、设置、审计与备份任务 | Admin 编排，Provider 解释凭据，Store 原子提交 | PostgreSQL | 已提交事实用于恢复配置；发布快照由这些事实构建 |
| 请求使用的配置与目录 | Core 编译并发布，Provider 提供目录与能力，Runtime 提供扩展集合 | 进程内不可变快照 | 新请求读取当前发布，已开始的请求保留旧代次。配置无法确认时暂停新请求，目录刷新失败按[发布规则](#7-控制面与-revision)处理 |
| 导入任务与未执行的条目 | Admin 管理所有者、容量及执行进度 | PostgreSQL 与接收进程 | 失联后未开始项跳过，执行结果不明的条目保留待核对 |
| Client Key 费用 | Core 提交结算，Store 写入 | PostgreSQL、单机内存缓冲 | 单机未落库费用可能随进程退出丢失。集群按持久登记核对，待核对项独立于观测保留期 |
| Client Key 金额窗口与已落库费用事件 | Core 定义预算与时序，Store 执行事务 | PostgreSQL | 按请求 ID 幂等登记，日历／显式窗口共用账本；窗口版本及最近操作参数原子提交，独立于请求观测与日志保留策略 |
| 请求、进度与运维观测 | Core 或相应操作所有者产生事实，Store 异步写入 | 有界内存队列与 PostgreSQL | 排队、写入或关闭失败可能丢失；已确定的客户端结果不随记录失败改变 |
| CPR 互联共享权限与上游观测 | Admin | PostgreSQL 的 Key 与账号额度记录 | 刷新排程属于运行期；原始观测时间与本地查询时间分别解释 |
| 插件包体、安装来源、制品接受事实、实例配置与私有状态 | Admin / Store | PostgreSQL | 信任绑定已接受摘要；Runtime 按持久化事实准备发布集合，不自动重放未提交迁移 |
| 独立端点的任务与账号绑定 | Runtime 提交，Store 按实例、Client Key 和任务标识摘要确定唯一归属 | PostgreSQL | 插件指定有效期，可主动释放。有效绑定阻止删除 Key。删除实例或原账号时一同清理 |
| Key 准入与账号租约 | Core 控制请求准入并申请账号租约，Store 原子裁决，Provider 持有准入后的守卫 | Redis | 释放或 TTL 回收，失去在途并发租约时取消请求 |
| 会话错误保护 | Core 准入与执行协调器 | Redis | 客户端 Key 记录、逻辑会话和策略版本隔离，失败计数与冻结分别到期，无探测任务 |
| 账号冷却与错误保护 | Provider 提供上游分类，Core 定义保护规则，Admin 编排探测恢复 | Redis | 按账号、凭据与相应代次核对。模型冷却、整号限流、保护冻结独立解除 |
| OpenAI OAuth 的 Cloudflare Cookie | OpenAI Provider 校验和回放，Store 原子更新 | Redis | 按本地账号、上游用户和工作区隔离，缓存缺失或不可用时跳过，不推进凭据版本 |
| 会话亲和与原生续接 | Core 冻结策略，Provider 确定协议身份与原生归属，Store 保存绑定及续接元数据 | Redis。连接内状态随上游 socket | 版本冲突重新选号，原生续接缺失时依协议要求完整重放，连接重建不能恢复旧状态 |
| 失败轮次与 OAuth 待完成流程 | Core 保存终态重试标记。Provider 或 Admin 管理授权流程的有期认领 | Redis | 标记过期后重获相应退避预算。OAuth 因过期无法认领时须重开授权流程 |
| 账号近期请求量 | Core 统计与快照周期，Store 保存，Host 监督 | 进程内存与 Redis 短期快照 | 重启只恢复仍在统计窗口内的计数；未保存或快照不可用时重新积累 |
| 控制面登录会话与登录限流桶 | Admin AuthService | Redis | 保存身份、绑定 ID、有效期和计数，不保存原始凭据；无法恢复有效会话时不据客户端 Cookie 重建身份 |
| 日志、OAuth 恢复记录、在线更新状态、备份暂存 | Host 或所属任务所有者 | `.runtime/` | 本地文件各自按写入与清理合同维护，不替代业务数据库 |
| 重置卡库存与消费结果 | 对应 Provider 的上游 | 上游服务 | 本地计划不能证明卡片仍可用，消费前重新核对 |
| 重置卡自动使用配置、发现时间与未决幂等键 | Admin 编排，Store 持久化 | PostgreSQL 账号记录 | 账号删除时清理，重启沿用已保存时间及幂等键 |
| Provider 公开模型与官方发布资料 | Provider | 账号目录表或运行时缓存 | 由官方来源刷新，与用户身份选择分开；过期目录的资格边界见[模型目录](#账号模型目录) |
| Windows 安装包临时直链 | Host | 进程内短缓存 | 按需解析、严格校验并在到期前丢弃，不持久化或代理包字节 |

OpenAI Provider 只把 `__cf_bm`、`_cfuvid`、`cf_clearance` 放入上述缓存。每条按上游有效期回放，最长 30 天，未指定期限时保留 24 小时。并发响应按名称、域和路径合并，只更新自请求发出以来未变的条目。Cloudflare 挑战缩短本次请求回放的 Cookie 有效期，路径被拦截时清除本次回放的 Cookie。两者都跳过并发更新过的条目。登录会话与设备标识仍属 PostgreSQL 凭据，Cloudflare 恢复不改写它们

资源寿命由实际持有者管理：Core 持有逻辑请求与 attempt，API 持有下游连接，Provider/transport 持有上游连接，Runtime 持有 RPC 调用资源。
Host 监督进程和后台任务，各所有者负责传播取消及收尾；连接重建不等于恢复原生续接状态。进程关闭策略见[启动与关闭](#启动与关闭)

Core 根据启停、凭据、额度访问和整号冷却判定整号状态。已过期的额度拒绝释放调度限制，展示仍可保留最近的额度观测。Admin 在整号状态上叠加有效的模型限流和模型组额度拒绝，统一列表、详情及 Dashboard 的展示状态，容量统计保留整号口径。Provider 随额度快照提供最后一个模型组拒绝的截止时间。Store 同步保存或清除该时间，在分页前按与展示一致的凭据版本和到期条件筛选

[会话错误保护](api.md#会话错误保护)对 Responses 的每次生成请求检查冻结状态，早于客户端并发准入和选路。
协调器用与账号保护相同的结构化失败事实独立判定每次尝试。Redis 脚本原子计数，达到阈值时清除计数并设置冻结 TTL。
成功只清除准入时观察到或本请求最后写入的计数，迟到的成功不能解冻或覆盖其他请求的新失败。
状态操作有超时上限，存储故障时记录告警并保留原请求结果与重试策略。会话标识摘要和策略版本组成存储键，不保存错误正文

整号冷却、模型限流和错误保护分别保存。Store 按候选顺序分批读取冷却状态，每批共用 Redis 时间，单项数据损坏只返回该项的错误。Provider 根据各项结果判断候选资格

错误保护的解除与探测见 [Worker 与账号冻结](#worker-与账号冻结)，公开状态见[查询与账号字段](api.md#查询与账号字段)和 [Dashboard 容量与账号用量](api.md#dashboard-容量与账号用量)

PostgreSQL schema 由迁移目录按编号管理；冻结、升级与校验规则统一维护在[迁移文档](../backend/migrations/README.md)

<a id="9-credential额度与主动重置"></a>

## 9. 账号与上游状态

### 账号模型目录

Provider 发布模型、协议、操作与来源账号。Core 从当前快照取得这些事实，结合冻结的 Key 权限判断目录可见性与操作资格

| 判断 | 使用的事实 |
| --- | --- |
| 目录可见性 | Provider 声明来源时，至少一个来源账号须获准使用该模型。Provider 按来源提供原生条目，Core 选择授权来源并映射公开名，API 负责输出。原生目录读取失败时保留失败结果，只有未提供该协议原生目录的 Provider 才从通用画像转换 |
| 操作资格 | Provider 显式按账号声明操作时，目录和路由都取支持该操作与当前获准账号的交集。只提供目录来源不自动限制推理。受管适配器按自己的协议、操作与账号范围贡献候选。实际选号仍由 Provider 复核 |

| Provider | 目录的来源、版本与执行边界 |
| --- | --- |
| OpenAI | PostgreSQL 保存账号最近成功的目录、凭据版本、观测时间和 ETag。启动可复用相同正文并保留独立归属。只更新登录会话或设备 Cookie 时，当前套餐的已确认目录随凭据版本结转；令牌轮换或套餐不匹配不结转。目录刷新失败按账号凭据和套餐退避。原生 Responses 核对账号目录，管理员明确放行的账号白名单模型可交上游验证 |
| xAI | OAuth 按套餐读取目录，API Key 按账号和凭据版本隔离。同名模型合并只保留各来源一致的元数据，选号仍核对账号目录。缺少对应目录时可交上游验证 |
| Antigravity | OAuth 使用账号的 Cloud Code 项目目录或 AICode 体验目录发现模型、推理分组和搜索目标，API Key 从配置的 GenAI 目录取得模型和方法。同名模型由账号 A 提供生成、账号 B 提供计数时，只能使用 A 的 Key 只获得生成能力 |

OpenAI 从 Responses HTTP 响应头和 WebSocket 每轮 `codex.response.metadata` 核对版本。同一组头优先使用 `x-models-etag`，与账号目录一致时可续期，版本变化或缺少目录时触发后台查询。仅有 `x-model-etag` 时，只核对该账号目录中实际请求的上游模型。条目存在且 `model_etag` 缺失或不同时后台刷新该账号目录，匹配时不延长目录有效期。单模型版本不作为目录 ETag 保存

OpenAI 解析或恢复原生目录时按档位缓存 Daybreak 模型集合，随账号目录的凭据版本、套餐与刷新结果一起更新。Core 只选择声明相应原生能力的候选。Provider 在评分和租约前按账号与实际模型复核，管理端从相同快照读取资格。Core 在公开模型映射后按冻结的路由能力与适配器绑定过滤档位来源，API 将可用档位写入原生目录

账号权限与模型分组的解析见[路由与账号范围](#6-路由账号范围与-continuation)。单个平台读取失败、确认空目录与全局配置不可确认时的发布规则见[控制面与 revision](#7-控制面与-revision)。客户端字段见[模型目录 API](api.md#模型目录)

### 凭据、额度与主动重置

凭据、额度和管理员设置独立更新。Provider 验证凭据并解释认证、额度或账号拒绝，Store 按对应版本与观察时间提交。令牌续期不等于额度刷新，单次额度接口的 401/403 也不足以判定 refresh token 永久失效。手动与后台续期复用账号刷新租约，并在取得租约后复核版本。三个内置 Provider 的手动和后台额度查询共用按账号隔离的额度租约，与令牌续期独立

| Provider | 上游事实与写入约束 |
| --- | --- |
| OpenAI | Codex OAuth 从受信身份声明、PAT 从官方身份查询取得实际主体。令牌交换与提交持有同一账号刷新租约，迟到的 401 只作用于仍相符的令牌。额度接口、真实响应头和流内事件共用窗口合并规则，按凭据版本与原观测时间拒绝过期更新。具名额度、通用额度、点数放行及管理员设定的用量上限各有依据 |
| xAI | OAuth 查询官方额度与订阅，缺失的套餐观测保持未知。API Key 不使用 OAuth 身份、续期或官方额度操作。普通续期保留当前账号资料与额度，显式凭据轮换按事务失效约定处理 |
| Antigravity | Google OAuth 重新核验权限与主体，API Key 按配置的 GenAI 地址工作。模型、分组及成员的额度观测绑定凭据版本。真实配额拒绝优先作用于可确认的额度组，归属不清时仅限制目标模型。分组拒绝按同一截止时间调度和展示。已启用账号的连接测试正常完成生成且排除点数放行后，只解除发送前同组已有的拒绝，窗口消耗和其他组保持独立。全部相关额度耗尽才限制整号。明确的停用或验证要求独立于普通权限拒绝，正常续期不能清除较新的拒绝 |

**Antigravity**　请求内 OAuth 恢复与后台续期按实例、账号及凭据版本合并。令牌可能轮换，推理取消仍须完成已开始的交换与写回。Provider 确认同主体有不同且有效的令牌后，Core 按交付、副作用及剩余预算裁决原账号重试

生成和后台查询按账号、凭据版本、代理及请求身份隔离连接。仅同身份共享在途查询，取消不留后台任务。目录复用解析结果，Store 每读核验资格。先交付生成正文，终态前合并一次积分反馈，限时持久化，按请求起点隔离迟到观测

OpenAI 与 Antigravity 共用[重置预热](api.md#额度桶与预热)的等待时间、长周期复查间隔与分批规则。Provider 解释平台额度和使用证据，按账号持久领取复查机会，取得新额度后重新核对账号与窗口，再领取预热请求

Antigravity 按已确认的模型归属应用分组调度上限。定时与重置预热共用平台 Worker，按账号和额度组核对窗口与成功生成记录，发送前原子领取。预热绑定目标 OAuth 账号，复用模型准入、冷却、租约与生成终态校验，本次请求关闭付费积分授权

**[导入与 OAuth](api.md#账号能力导入与-oauth)**　凭据提交、缓存失效、发布后，Admin 按 Provider 决定分派额度首查。同身份仅换令牌时可按平台规则保留观测及预热进度。OAuth 和后台操作用全局身份，Key 覆盖只限对应模型请求

**OpenAI**

- **预热**　按桶与定时预热共用 Worker。Provider 解释窗口、使用证据及重置时间。Store 按账号、凭据和快照版本原子领取，取消或重启不重放
- **[额度点数](api.md#额度点数)**　Provider 据明确观测放行，关闭自动使用即撤销。点数未知时，原生推理取得账号租约后原子领取探测资格。每次耗尽限一次，轮询或会话准入冲突时归还。历史拒绝须与通用窗口触顶、恢复进度同次观测才算套餐耗尽。校正来源保留耗尽时间和领取进度
- **探测结果**　领取不改额度结论。租约保存领取时状态，跨窗口响应可确认点数可用，不覆盖请求期间新增的拒绝
- **订阅**　独立查询与个人信息共用读取逻辑，收发均核对身份和凭据版本，不回写额度。[管理接口](api.md#订阅信息)只返标准字段，[插件服务](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#公开服务)另返完整上游对象

**[主动重置卡](api.md#主动额度重置卡)**　上游决定库存及消费结果。Admin 管计划、下次发现时间和未决幂等键，Store 按版本提交

1. 组合模式按周额度检查与临期计划较早者唤醒，复查后每次只选一张
2. 手动、自动消费和计划开关共用 PostgreSQL 账号会话锁。加锁后查未决状态，发送前验锁。自动消费先查卡与适用额度，持久化幂等键再发送
3. 结果不明沿用原键确认。确认时同存首次复查时间并回读额度。Admin 按计划请求刷新，据周额度余量及 Provider 的周窗口恢复判断结束复查。改计划或重启不得覆盖未决消费

### 账号出站代理

`gateway-core` 提供按账号 ID 判断的 `AccountOutboundPolicy`。`gateway-egress` 的 `AccountEgress` 将账号与权限读取入口绑定。Provider 负责构造请求和处理响应，发送 HTTP、重试、WebSocket 握手与业务消息时才检查权限。客户端和连接池不保存检查结果。宿主管理的插件传输通过所选账号的连接执行同一检查，插件协议不传递策略或权限凭证

内置账号绑定受管代理。Provider 在推理、OAuth 服务端交换、额度及目录查询中使用账号的有效出口。显式代理建连失败不会默默直连。未绑定代理或禁用策略为使用默认出口时，`gateway-egress` 为 HTTP 和 WebSocket 按目的地解析部署默认代理与绕过规则。停用保留绑定，代理位置覆盖随其停用。独立平台遇到代理停用时按[插件账号规则](#独立-provider-的发布与调用)处理

禁用策略为暂停账号活动时，绑定的内置账号保留启停设置和本地资料，退出调度并停止向上游发送请求。PostgreSQL 的 `account_outbound_proxies` 视图从代理状态与策略派生 `requests_blocked`，账号表不另存暂停标记。配置快照在同一事务从 `egress_blocked_provider_accounts` 读取受限账号集合，覆盖仍被连接持有的非路由账号。Core 核对配置版本后，先更新发送权限再发现模型目录，调度范围共享同一份集合。每次发送在内存按 ID 检查，复用旧连接也读取最新权限。

配置发布通知与定期对账负责同步各节点。首次加载前和配置快照暂停时拒绝账号出站。节点间传播有延迟，数据库提交与各节点生效之间不保证原子切换。权限范围限于宿主管理的账号请求，不涵盖外部进程自行创建的网络连接。

Admin 拥有代理配置与诊断，Store 在同一事务校验版本、同步绑定及生效地址并审计。修改、启停或解绑推进配置 revision，凭据版本独立。连接池按出口隔离，已开始的请求可沿原连接结束。代理测试结果只用于诊断，不能成为账号授权或导入条件

导入需要在上游交换前解析出口，并在凭据提交前保护所用代理配置。Store 使用有界的独立会话持有共享咨询锁，变更端检查同一资源的独占锁，网络等待不占用提交事务。取消或退出释放该锁。代理认证信息按凭据保护，配置、测试与解绑合同见[独立代理管理](api.md#独立代理管理--managed-proxies)

### CPR 互联观测

Admin 的 `peer_link` 用例分别处理授权共享和上游消费。共享端复核请求冻结权限、当前分组、共享开关及 Provider 声明的直连认证类型，再从本地账号、模型、额度和 Key 账本生成授权的数据块。共享查询受并发与响应大小预算约束，不回源，也不转发远端快照。身份与响应合同见 [CPR 互联 API](api.md#cpr-互联只读协议)

接入端由 Provider 声明可接入的账号并提供连接事实，Host 经账号出口执行受限 HTTP，Admin 解释发现、授权、访问状态及调度信号，Store 用账号额度端口保存观测。调用网络期间释放数据库资源。首查、手动刷新与定期刷新共用并发额度，同一账号的并发刷新合并

识别结果绑定当前连接，原始观测时间和本地查询时间独立。明确不支持或关闭共享时撤销身份，普通鉴权失败清除共享数据并保留已识别身份。重新授权或出口变化使旧观测失效，写入时用凭据版本、连接与观察时间阻止迟到响应恢复旧授权。周期任务按现有观测、后续使用和耗尽窗口复查，未知和过期的数据不形成新的调度证据

部署标记持久化于 PostgreSQL。Provider 从只读端口取得已识别的互联身份，只向对应节点发送转发路径。路径随请求继承并隔离 WebSocket 连接，入口发现本节点重复出现时拒绝转发。额度同步不改变凭据或独立冷却，面板与调度使用同一份连接观测

<a id="10-观测与后台任务"></a>

## 10. 观测、错误与后台任务

管理观测、账号详情与凭据导出、统计投影、请求及运维写入、清理与备份共用[业务池连接预算](../deploy/README.md#配置归属)

- 等名额与取连接共用期限。观测读取、统计投影总时限含排队，写入与备份各有执行期限。统计事务内另设 SQL 时限
- 超时或取消后，Store 等 SQLx 完成协议收尾、回滚与归还连接才释放名额
- 请求列表总数与候选页共用快照。深页先按时间分段，再从较近一端读取，顺序和页码不变

Store 从源请求维护窄事实、15 分钟和小时统计。宿主[分组页](api.md#6-账号分组)按当前内置成员汇总账号费用。[插件报表](#用量维护服务)可按请求发生时的路由分组统计

- **平台范围**　[Store](../backend/crates/gateway-store/src/postgres/usage_facts.rs) 在分页、计数和聚合前筛选。原生管理与 Key 自助页只查询明确归属内置平台的记录，排除插件来源和未选平台的错误。缺少执行身份的导入明细和外部贡献也须有明确的内置平台标识
- **汇总归属**　新投影在插件和未归属请求的汇总键末尾分别标记 `plugin`、`unknown`。内置请求沿用原键。[0069](../backend/migrations/0069_plugin_providers.sql) 保留已有汇总及构建进度，不重建历史统计。请求到期时按原汇总键撤销贡献
- **查询**　数据库合并完整桶，精确聚合边界和汇总无法表达的筛选，按输出分组返回。同步查询账号用量时，在同一快照补齐待投影版本
- **更新**　同一事务撤销旧贡献、合并新计数、金额与分布并替换事实。构建期间仅调整已扫描前缀。批量删除空组，按受影响分组批量重算不可相减的极值
- **消费**　为仍存在的源请求预留部分名额，其余按入队顺序处理。清理积压时同时发布新统计和撤销旧贡献
- **批量**　Worker 跨周期保留批量上限。整轮无进展超时或存储超时则缩量，满批快速完成则恢复。维护锁竞争造成的空轮不重置上限
- **收尾**　队列与历史回填均不足一批，且重置与时间桶重建均未推进时结束本轮。新增请求、未提交事务与未确认版本留待后续周期

**[用量洞察](api.md#记录范围与统计口径)**　Admin 按卡片指标查询计数、金额或分布，原生缓存固定内置范围，按时间、筛选、粒度及聚合内容隔离。插件用量查询独立执行。费用与缓存节省共用金额观测，分别生成趋势与摘要

- 性能卡仅「负载」查询并发，Key 用量与 Dashboard 趋势不查。完整洞察按是否查询并发隔离缓存
- Store 在同一快照按请求起止时间聚合，运行中计至区间末尾。各桶按持续时间计算平均并发及峰值，Admin 按有效时长加权合并均值并取全局峰值。只读请求记录，不读 Redis 租约，不参与准入

### 额度预测

额度预测由 Admin 从只读样本推导。Store 在同一数据库快照提供区间累计用量和有界的历史 Provider 文档，Provider 解释额度桶、套餐及重置身份。查询不触发上游刷新。预测使用已记录的 Token 或金额，缺失的数据不以请求数补造，结果不写回额度、调度或费用账本

采样在同一账号和同一窗口内比较进度。重复读数不提供新证据，额度回落、累计倒退、套餐变化或窗口重置须按断点重新判断。历史读数按完成时间关联，不能精确归属时不补算用量。采样阈值与返回值见[周/月额度预测](api.md#周月额度预测)

Store 对完整桶合并累计量，对边界和待重建区间读取窄事实，按同一快照校正尚未投影的请求版本，并从订阅用量中扣除 Provider 已标记的点数请求。插件读取额度历史复用时间索引与 Provider 解释器，仅返回观测。合同见 [SDK 基础事实](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#基础事实)

### 请求记录与交付

逻辑请求观测由 Core 在初始化 `NewModelRequest` 时从当前 operation 组装，协议层统一解析通用字段。
这一阶段可能已包含 request 中间件改写，不自动等同于未经处理的客户端原文；实际出站与响应事实由所属 attempt 另行记录

| 观测来源 | 归属与合并方式 |
| --- | --- |
| 当前正文与协议上下文 | 协议层解析推理强度、预热与压缩等通用事实，不依赖首个候选 Provider |
| 平台与业务操作 | Core 从请求持有的注册快照取得来源和实例。标准操作取操作类型，自定义端点取注册的操作名，例如 `sample.jobs.create` |
| 端点模型与续接私有状态 | 端点模型由目标 Provider 补充；模型请求优先查询候选中持有原生会话状态的 Provider，否则按候选补充恢复关联；插件私有会话不作为原生历史配置 |
| 内部调用分类 | Core 从可信执行上下文确定，客户端同名字段不能覆盖 |
| 上游发送与响应 | Provider/transport 提供 attempt 事实，不反向覆盖成客户端原始声明 |

Provider 的补充不覆盖协议层通用解析。历史推理配置只作为协议解析的显式输入，配置更新、历史配置与顶层值的优先级，以及 Messages 的显式值口径，统一遵守 [API 记录口径](api.md#记录范围与统计口径)

首次进入 Provider 准备阶段即可记录平台归属。尚未选定平台时保留为空。跨平台重试只有在新执行器返回的冷流通过校验后才替换上次尝试的归属

重试前清理所属响应的用量、费用、计时与响应 ID，丢弃的 attempt 不得污染最终响应计量。
Client Key 账本独立累计各次 attempt 已取得的费用，不能因重试清空既有费用或未知计费状态

Provider 独占首事件、首字、首推理和首正文的观测，以及上游计时的协议解析，通过类型化响应观测交给 Core。
Core 只接收这些事实并记录请求总耗时，不从 canonical 事件补记输出计时；
未观测到的时间保持未知，各 Provider 的首字边界见 [记录范围与统计口径](api.md#记录范围与统计口径)

请求观测通过有界进程内队列异步投影到 PostgreSQL。每个进程最多同时执行 5 个观测写入，且不超过业务连接池上限的一半。
普通额度之外预留四分之一容量给失败与请求生命周期记录，
进度更新不能消耗预留；同一请求仍按入队顺序写入。容量耗尽、Store 暂不可用或进程退出超时时，
观测记录可能丢失并累计指标，拥堵与写入失败告警按累计计数限频，不改变客户端响应。
Usage 详情中的 attempt 因此是 best-effort，并通过
`attemptsComplete: false` 明示不完整性

`model_requests` 保留身份、生命周期、业务检索、用量和费用列；请求与账号快照、路由展示信息、
计时、调度、传输、响应和恢复耗时存入受类型与完整性约束的 `request_observation_json`，不另存同义列。
Store 按生命周期原子更新所属分组，保留其他阶段的事实；查询通过 `model_request_observations`
集中提取类型化字段，Admin 与 API 不依赖数据库 JSON 路径。官方计时与本地计时分别归入
`timings.upstream` 和 `timings.local`，缺失保持未知。原始错误、Provider metadata、费用快照及
诊断轨迹仍按各自合同独立保存

[Store](../backend/crates/gateway-store/src/postgres/execution/diagnostic_trace.rs) 在终态写入时校验诊断快照的 JSON 对象和 128 KiB 上限。
它从原文提取 `turnHash` 到 `continuation_turn_hash` 供续写关联使用，将完整原文按 Zstd 级别 1 压缩到 `diagnostic_trace_zstd`，与用量、费用同一次更新。
压缩失败时记录告警并保留终态和续写关联。列表和统计不读取快照，只有记录详情和续写回放选中的出站样本按同一上限解压。
迁移 0070 删除旧诊断列 `diagnostic_trace_json` 并重建观测视图，不回填。旧快照随升级删除，涉及历史请求的续写证据可能缺失

#### 插件调用追踪

1. 有扩展的模型请求在请求中间件前创建 `TraceContext`，由 `ExtensionCallScope` 显式传递。每次尝试继承同一时间线与自己的尝试序号。嵌套模型请求保留递归边界，另起时间线。无扩展时沿用协调器的创建时机
2. [Runtime](../backend/crates/gateway-plugin/runtime/src/rpc/trace.rs) 记录 `plugin.call` 首结果与 `plugin.stream` 消费终态。每次调用新生成的 `spanId` 只用于关联诊断。执行准入、并发回调区间和其中的 `next` 等待分别记录，不能用总耗时相加推断链路开销
3. 策略及中间件适配器校验返回值后记录 `plugin.decision`，只保存固定的决定类别和规则数。Core 负责候选、最终账号或无账号上游、重试许可和实际尝试。插件提名与宿主最终执行目标分开记录
4. 记录沿用有界请求轨迹和 `request_trace` 日志。只有模型请求终结时已经记录的事件进入快照。模型会话外的入口调用、执行前拒绝和异步观察的迟到结果可按各自请求 ID 检索日志，交付路径不等待观察器。管理端[使用记录详情](api.md#插件调用与宿主选号)仅投影白名单字段，淘汰或缺失的事实不补猜

Core 按请求内的首事件序号关联后续阶段。每个阶段使用宿主构造的有界事实，单独记时、记录日志和计数。快照将后续阶段嵌入所属调用，按调用整体淘汰。协调器将通过字节预算检查的快照文本交给 Store，写入时不重新构造事件树

插件调用的二进制段与整个进程的资源开销口径不同。查看加载层数、管道传输、RSS、处理器分配与排空成本时，运行[中间件基准矩阵](../benchmarks/src/scenarios/middleware/README.md)

请求行记录执行时的平台来源 `provider_origin`、插件实例 `provider_instance_id` 和业务操作 `provider_operation`，统计事实按该归属投影。停用、升级或删除实例不改写历史归属。按实例或业务操作查询只匹配有对应身份的记录

独立平台可在标准模型或自定义端点的完成事件中[上报业务数据](../backend/crates/gateway-plugin/sdk/docs/providers.md#上报业务数据)，两者共用 `provider_observation_json`。插件筛选并解释业务数据，宿主接收按 UTF-8 紧凑编码后不超过 32 KiB 的 JSON 对象。未提供时留空。对象中的业务字段不决定平台身份、费用或任务归属

仅用于展示的上游耗时可存入 `timings.upstream.extensions`。数据库限制对象大小、字段数量、键名和毫秒范围，
Store 用同一类型写入和读取已支持的指标，列表和详情共用子对象查询。新增同类指标无需修改视图或逐项登记数据库字段。
筛选、排序与聚合仍使用独立的类型化字段

`model_requests.deadline_at` 是异常回收租约的到期时间，运行会话持续刷新，且不超过显式执行截止。
进程退出后停止刷新，Worker 按过期租约收敛遗留的 running 记录；该观测续期失败不取消客户端执行

模型执行 ID 与上游请求 ID 分开保存，入口 ID 关联认证、解压和解码等 HTTP 阶段。失败 attempt 的上游关联优先取对应的 Provider 错误，未提供时再取该次响应观测。HTTP 接收时长包含正文读取与入口处理，不计入模型执行耗时

**首次尝试**　Provider 准备阶段不得发送上游握手或业务载荷，也不得另起发送任务。Core 校验元数据并登记 attempt 后才可读取响应，含 attempt 中间件

- 首个合法 ProviderStream 建立后同时创建请求行和 attempt。即使未收到首事件也保留真实尝试
- 已进入 Core 会话，建流前无可用账号、准备失败、超时或取消时，在同表补写失败终态与诊断快照。确无尝试时计数为零，账号及传输留空
- 首写失败或缺少 metadata 时，不得伪造零尝试、账号、传输或 `not_sent`

Provider 流返回错误时，Core 会话保留原始错误、随附事件与重试决策，取消单次等待后可继续处理同一次失败

终态观测写入由会话持有；事件等待被取消后，后续 poll 或 detached finalizer 继续同一个 future，
保留原结果及完成时间，不重复创建请求。观测写入失败仍为 best-effort，不阻断费用结算与准入释放。

外部请求在 Key 准入阶段因频率、并发或排队限制被拒绝时，Core 保留请求快照和准入耗时。
Store 直接写入一条失败终态，不创建运行租约、上游尝试或费用事件。此时尚无平台归属，记录保留在全平台范围，原生页面不计入失败数。执行并发统计也排除此类请求

其余执行会话前的拒绝仅记录运维事件。API 通过统一 HTTP 入口记录鉴权、解码与中间件提前失败，
Core 负责路由、权限、取消、期限与其他准入拒绝。是否进入 Core 观测由内部交付标记传递，不能用预分配 ID
或响应头推断，同一次拒绝只记录一次。入口 ID 关联 HTTP 事件，排查时按该 ID 查应用日志。未选定平台的业务错误不进入原生运维列表和诊断导出。
异步投影仍可能延迟或丢弃，不能将“无记录”解释成没有发生错误

**用量口径**

- 仅完整交付的成功推理计入 Token、延迟与成本。Responses 按 `generate: false` 判为 `prewarm`，不采信单独的 metadata 声明
- Responses WebSocket 每轮请求没有独立的 HTTP 状态码。插件自定义 WebSocket 端点按整条连接计量，明细保留握手状态码 `101`，仅在成功交付、正常完成且有用量证据时计入完成用量
- Store 统一从账号用量及额度预测排除 OpenAI 原生预热和零上游尝试的本地预热。保留审计、额度观测和费用事实，未知费用不记零，Key 结算不变
- OpenAI Responses 统计与本地估价取最终出站 `service_tier`。未发则留空，按标准档显示及估算。上游回显另存 `upstreamServiceTier`，不改客户端响应，不据此判定加速

### 错误与诊断三层边界

| 出口 | 决定与责任 |
| --- | --- |
| 模型数据面 | API 按入站协议编码。能够交付的原始上游响应保留其状态、头与正文，本地错误使用稳定机器码和安全英文。Provider 单独声明的客户端恢复信号保留真实失败事实 |
| 管理控制面 | 用例或 Provider 选择公开错误类型与安全参数，API 输出 Problem，前端本地化。认证、未匹配路由和解析拒绝共用该协议 |
| 受控诊断 | 本地原因链、原始上游响应与实际发送状态分开保存。授权下载由 Admin 收集已有证据，API 对照凭据和认证合同重新脱敏，并标出缺失或截断部分 |

稳定错误分类用于恢复与账号处置。协议校验方提供字段路径和安全消息，Provider 或 Runtime 在仍持有原始失败时附加来源。Core 保留底层原因和次要清理错误，限制原因链的节点与字节。回滚或诊断失败不覆盖主错误，连接测试从执行事实确定故障来源和发送状态

作出处置的边界记录错误。模型请求复用请求观测，管理请求由 API 记录，后台任务由监督器或消费失败的所有者记录。普通日志只写稳定类别和关联身份。受控详情写入失败时，原始正文、上游自由文本和 URL 中的凭据仍受保密边界约束

**诊断**　[原生诊断导出](api.md#诊断与恢复关联)按请求和运维错误两种入口统一限制请求范围。Store 分别核对关联请求、尝试与恢复目标，独立系统事件不引入范围外的业务记录。诊断复用有界观测队列。Core 管事件预算及失败摘要，Provider 在协议解析和状态决策处补充安全事实

1. Store 按恢复关联、轮次及响应标识定位 WebSocket 同链请求，提供已确认发送的最终尝试
2. Admin 核账号及用量。同 Provider 由所属平台比较出站缓存键与历史前缀。OpenAI 只采集大小、输入统计及脱敏关联，数量不能证明历史一致。连接内增量续接另验摘要
3. 详情与诊断包共用比较结果，普通详情不返出站标识摘要。导出统一截止、条数与脱敏规则。见[诊断合同](api.md#诊断与恢复关联)和[排查步骤](../deploy/README.md#请求错误排查)

### Worker 与账号冻结

Worker 由各 Bundle 贡献、由 Host 统一监督：

- Store：过期请求恢复、PostgreSQL/Redis 观测队列和近期请求快照任务装配
- Host：历史保留任务，持有调度、单轮行数/批数/时长预算、取消和日志；Admin 校验[保留窗口](api.md#历史保留)，Store 执行有界批量删除
- Core：`runtime` owner 的 RuntimeSnapshot 周期对账和 Redis change 订阅
- Admin：S3/R2 备份 daemon，负责调度、执行、删除收敛与保留清理；
  以及账号错误保护 worker、重置卡自动使用和公共 CPR 互联同步
- Provider：credential refresh、quota/catalog 健康、账号预热和官方版本/etag 检查

官方身份资料由各 Provider 验证来源和制品，并将版本、平台、架构及对应制品信息作为一组发布。缓存续期保留原核验时间，更新失败保留已核实身份。后台同步不修改用户的身份选择。互联同步的排程、失效和观测提交见 [CPR 互联观测](#cpr-互联观测)

Daemon 每次运行持有独立的取消与成功进度上下文，实际工作或依赖检查成功后由 owner 上报。
Host 据此清除连续失败与当前错误、重置重启退避，并保持 `Running`；仅重启不会恢复健康，
已退出运行的通知不影响新运行。周期任务按调度间隔检查成功新鲜度，daemon 的空闲或长任务
不受重启退避时长限制，运行中的依赖健康由相应探针和业务 owner 负责

关闭时，尚未首次运行或正在重启退避的 `OpsFlush` 任务会收到已取消的上下文，执行一次有界排空。其他处于退避期的任务直接停止

预热与备份按部署时区解释本地时刻，缺失时刻跳过、重复时刻取较早一次。
Store 在 `provider_task_cursors` 中按平台和任务名保存最近领取的 UTC 计划时刻。定时预热使用 `warmup`，只领取晚于当前游标的时刻。各平台、各任务独立推进，重启或回拨不重复领取历史时段。
游标独立于管理配置的替换与版本发布；取消仍沿既有 worker lease 生命周期释放。
备份设置中的时区仅记录游标来源，切换后从当前时刻重算未来游标，不补跑旧计划。
游标重算核对启停、Cron、来源时区及旧游标。Admin 按同一创建时间生成备份对象键和到期时间，Store 入队时核对存储版本。计划备份还核对保留天数，入队与游标推进同事务提交，冲突时跳过本次任务

账号错误保护由 Core `account` 定义规则与原始结构化失败事实，Admin 校验配置，Store 与设置事务一起维护保护专属代次。
规则编译结果随运行快照共享，普通 attempt 不额外读取数据库配置；关闭时跳过保护端口。Provider 只提供实际账号、凭据版本和上游字段，
公共 ProviderStream 在发送前取得状态代次，每次 attempt 只在匹配失败或完整成功时提交一次反馈，不改变协议分类或重试裁决

Redis 按账号、凭据与策略代次隔离计数，原子完成递增、有效期续期和阈值冻结；同一次冻结不被迟到普通失败反复延长。
完整普通成功仅清除执行开始时所属的未冻结证据，手动解除、凭据变化及策略替换后的旧反馈失效。
保护与上游限流、模型冷却分别保存，调度复用聚合冷却事实；保护不写 PostgreSQL 账号错误状态，也不改账号并发上限。
反馈持有在请求生命周期内，单次存储等待有界，失败保留原始客户端结果，不启动脱离请求的后台写入

冻结保留规则标识和名称以及恢复时长、模型快照，不保存原始错误正文。需要探测的冻结到期后仍阻止调度，
Admin worker 复用固定账号连接测试并指定恢复用途。Provider 持有账号租约，只读取账号状态，避免响应 Cookie 等反馈推进凭据版本。
Worker 按探测结果、凭据版本及冻结代次解除或顺延保护；旧探测不能覆盖新冻结或管理员操作。
关闭保护或探测后，已有冻结在当前截止时间后解除；普通成功不解除已有保护。匹配与资源限制见[错误保护 API](api.md#账号错误保护)

共享采集任务由 Worker 按工作对象申请 Redis 租约。各进程自行维护本地客户端资料，并处理本进程收到的模型 ETag。集群进程每 30 秒同步共享目录和互联观测的变化，避免冷启动后继续使用空目录。OpenAI 和 Antigravity 读取持久目录，xAI 根据共享的目录变化标记触发重读。该周期不在推理路径上

备份由 PostgreSQL 记录执行者、租约和执行代次，续租、完成和删除都须校验归属。接管时先核对远端对象，结果不明则保留记录。重新导出使用独立代次的暂存文件与对象键，其他 Worker 缺少本机文件不能据此判定失败

## 11. 生命周期、安全与恢复

### 启动与关闭

初始化配置、存储、Provider、Core、Admin、API 与 Worker 后接流。就绪探测 Core 和 Store 依赖，综合健康另查文件日志及关键 Worker。远端发行和客户端下载按需解析，插件启动只查本地发行身份

重启、OS 关闭信号与内部取消共用[排空流程](../deploy/README.md#停止与重启)

1. Host 撤销就绪，拒绝新执行和新 WebSocket 轮次。已有执行等到期限后取消，单机默认不等
2. 登记覆盖准入、会话和断连后清理。终态、费用及并发释放可入队。登记清空或收尾超时后，用剩余预算停止 Worker、排空队列并释放资源
3. 取消目录同步、额度查询和冻结探测。OAuth 停领账号，限时完成在途令牌交换和写回。记录超时任务身份，退出时终止剩余连接
4. 观测和[费用](#client-key-限额与结算)独立排空，内存待写数据可能丢失

### 凭据、日志与诊断

内置与独立 Provider 的账号凭据都以明文保存在 PostgreSQL 的 `provider_credentials_json` 字段中，数据库与备份按敏感数据保护。内置 Provider 统一使用 `schema_version` 和 snake_case 字段，凭据内容由所属 Provider 解释。管理端定义[账号文件](api.md#cpr-账号文件)的公共字段，Provider 显式选择导出的凭据与连接参数

独立 Provider 账号沿用公共账号 ID、分组、并发租约和账本。实例独占平台名与账号资源，插件自行解释 `schema_version` 和 `material`。读取凭据时，Store 核对已启用的实例、配置版本、制品摘要、账号归属和凭据版本。执行载荷中的账号凭据禁止写入诊断日志。备份和访问控制见[部署说明](../deploy/README.md#独立-provider-账号)

OAuth pending flow 使用带期限与所有者的一次性 claim，事务提交后才消费，失败时释放。明文读取限于明确的敏感接口

Host 分开管理普通日志、OAuth 恢复与请求转储。后两项默认关闭，开启后可包含原始令牌、头和正文。HTTP 入口镜像可在包装正文前独立跳过，不改变模型报文转储和入口失败事件。转储随实际消费采集，取消、读取失败或未消费的内容标记为不完整。配置及保留期见[日志与保留窗口](../deploy/README.md#日志与保留窗口)

请求只执行有界采集与入队。每个文件通道按条数和字节限制容量，为高严重度记录预留名额。丢弃和保留失败进入健康状态。错误、受控详情及诊断下载的分工见[错误与诊断三层边界](#错误与诊断三层边界)

写线程负责刷新缓冲和切换分片。启用异步压缩时，独立归档线程合并轮转通知，串行执行压缩和过期清理。
同步默认由写线程完成。启用异步轮转后，有界队列按序将旧文件句柄交给独立同步线程。归档和清理排除活动、待同步及同步失败的分片。
插件命令独占网关日志目录下的子目录，写入和归档线程退出后才释放目录锁

### 在线更新与回滚

- Host 按平台、发行身份、SHA-256 及归档路径校验同大版本发行物。后台持锁，状态落盘后才发 SSE 终态。HTTP 断连不取消已受理任务
- [发行打包](../.github/scripts/migration-manifest.rb)生成迁移清单。Host 提取清单并在换包前调用 Admin，Admin 校验发行身份，依据 Store 的[只读预检](../backend/migrations/README.md#在线升级预检)结果决定是否继续。Host 在文件交换前后复核配置版本
- Store 仅在完整迁移时执行目标程序内置的[前置修复](../backend/migrations/README.md#前置修复)，与对应迁移共用事务。文件回滚不执行迁移，也不回退数据库
- 二进制、Web 与官方插件目录整组交换或回滚，失败或取消恢复原组。重启前 Admin 核对发行摘要和插件配置版本对应的风险确认，Host 锁内复验。新进程经管道等旧进程解锁，再逐实例准备插件
- 运行版、通道候选与磁盘待重启版分别核对。Host 用发行指纹、安装记录及文件校准，仅完整可验的备份可回滚。见[更新 API](api.md#11-版本更新与重启)和[在线更新](../deploy/README.md#管理端在线更新)

### 数据库恢复

Store 用同一可重复读快照导出业务表、已发布小时汇总、完整 schema 及迁移记录，排除请求、诊断、审计和可重建投影数据

业务备份按平台合并已发布的小时用量，用备份 ID 标记并转成 `usage_contribution`，与插件贡献一同保留。恢复后重建原生投影保留历史基线，新请求继续追加。在线清理的统计撤销规则不变

任务统一持有导出进程、事务和压缩文件。取消、失败或超时（15 分钟）终止子进程并删除残件。限额与 SHA-256 按压缩后实际上传字节计算

[恢复前须停应用](../deploy/README.md#人工恢复数据库)。停计划仍允许 Worker 恢复任务和删除远端对象。离线核对非终态任务、计划游标及到期条件，再验证对象存储并恢复计划

## 12. 修改与验收

按 [Workspace](#3-workspace-边界)、[状态所有权](#8-状态所有权)与[协议边界](#5-provider-与协议边界)追到决策方

### 后端自审

提交前沿完整调用链自审，PR 简述归属、复用、验证与缺口

- **职责**　复用解析、校验、分类和业务判断，调用方只传递或投影结果
- **状态**　可推导的状态不另设写入源。缓存明确更新、失效与并发约束
- **资源**　核实成功、失败、取消、超时后事务、锁、连接、任务及租约释放。异步清理不得误挡后续操作
- **并发**　核实 revision、幂等、重试、部分成功与过期结果。明确提交、发布及重试方，不重复补偿或放宽隔离
- **必要性**　删重复分支、无用转换、死代码与空转包装。特殊分支须有场景。测试验证结果及失败条件，不为过检增设防御、弱化断言或扩大重构

### 验证命令

组合根的 workspace architecture tests 检查成员清单、依赖 DAG、公开模块面、源码纪律以及生产/测试模块镜像关系；
全部 workspace 成员同时参与同级 owner 的依赖环检查；内置 Provider 的共同 owner 使用一致目录，计价模块禁止反向依赖所在 Provider 的其他内部 owner；
具体行为边界由各 crate 集成测试维护

后端验证从 `backend/Cargo.toml` 执行，仓库根目录没有 Cargo manifest：

```bash
cargo +1.99.1 fmt --all --manifest-path backend/Cargo.toml -- --check
RUST_MIN_STACK=16777216 cargo +1.99.1 clippy --manifest-path backend/Cargo.toml --all-targets --all-features --locked -- -D warnings
RUST_MIN_STACK=16777216 cargo +1.99.1 nextest run --manifest-path backend/Cargo.toml --features gateway-api/openapi --test main --locked --no-tests fail
```

测试使用 [nextest](https://nexte.st/docs/installation/pre-built-binaries/)，版本与[质量工作流](../.github/workflows/_quality.yml)一致
各 crate 的 `main` 测试入口统一构建，用例跨 crate 并发执行；本地默认按可用 CPU 数调度，
CI 使用 `--test-threads 8` 并发推进数据库、子进程和网络等待
局部验证可追加 `-E 'package(=gateway-store) & test(/^redis::/)'` 等过滤条件；资源受限时用
`--test-threads 4` 限制同时运行的用例数，编译并发另由 `--build-jobs` 控制
未安装 nextest 时可使用 `cargo +1.99.1 test --manifest-path backend/Cargo.toml --features gateway-api/openapi --test main --locked`，
同样设置 `RUST_MIN_STACK=16777216`；该入口只在单个测试二进制内并发，跨 crate 依次运行

线程栈设置与当前 CI 一致。Store 与插件 Runtime 的 PostgreSQL/Redis 集成测试需按
[本地测试库](../backend/migrations/README.md#本地测试库) 配置专用服务；未设置环境变量时，本地相关测试会跳过。
其他检查与界面验证按 [贡献与审查](../CONTRIBUTING.md#验证) 执行

独立插件的本地构建与验证入口见[开发指南](development.md)

文档更新条件、内容归属与行文要求见[文档职责](../CONTRIBUTING.md#文档职责与更新条件)
