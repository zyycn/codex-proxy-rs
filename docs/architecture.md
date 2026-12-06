# Codex Proxy RS 架构

HTTP 字段见[接口文档](api.md)，部署参数见[部署文档](../deploy/README.md)

| 阅读目标 | 章节 |
| --- | --- |
| 确定概念和修改位置 | [系统定位](#1-系统定位)、[Workspace](#3-workspace-边界)、[Core 内部职责](#33-gateway-core-内部-owner)、[修改与验收](#12-修改与验收) |
| 跟踪一次请求或增加协议字段 | [请求生命周期](#4-数据面请求生命周期)、[请求策略](#请求策略与事实)、[协议边界](#5-provider-与协议边界)、[路由与结算](#6-路由账号范围与-continuation) |
| 修改管理配置、导入或登录 | [控制面与发布](#7-控制面与-revision)、[后台导入](#后台账号导入)、[登录身份](#登录与查询身份) |
| 调整账号与上游行为 | [模型目录](#账号模型目录)、[出站代理](#账号出站代理)、[凭据与额度](#9-credential额度与主动重置) |
| 接入扩展或修改界面 | [插件扩展](#31-插件扩展)、[前端职责](#34-前端模块职责)，作者合同与布局分别见 SDK 和主题文档 |
| 判断取消、重启和恢复的影响 | [状态与资源所有权](#8-状态所有权)、[启动与关闭](#启动与关闭)、[数据库恢复](#数据库恢复) |
| 解释记录、错误和后台任务 | [观测与任务](#10-观测与后台任务)、[错误边界](#错误与诊断三层边界)、[请求记录](#请求记录与交付) |

## 1. 系统定位

Codex Proxy RS 是单进程、单副本运行的多 Provider AI 网关，同时提供：

- 面向客户端的 Responses、Chat Completions、Anthropic Messages、Gemini GenerateContent、Images、standalone Search 和模型目录协议
- 面向管理员的 `/api/admin/*` 控制面和 Vue 管理端
- 面向 Key 持有者的 `/api/key-usage/*` 用量与客户端配置接口、独立 `/key-usage` 页面，以及复用数据面认证的 `/v1/usage` 额度查询
- 固定的 OpenAI、xAI 与 Antigravity 三个编译期 Provider，以及插件提供的认证、中间件和管理扩展
- PostgreSQL 持久化、Redis 协调状态以及 S3/R2 数据库备份

Responses、Messages、GenAI 和 Chat 共用生成执行链。原生入口只选择同协议能力；
Chat 在 Provider 选定账号后直接转换到实际协议。OpenAI 的 API Key 支持 Responses 与 Messages，xAI 的 API Key 使用 Responses，Antigravity 的 API Key 使用 GenAI。
Client Key 限定账号分组，账号范围、模型能力与运行时健康决定候选 Provider。网关没有独立的 Provider Instance 层

| 概念 | 所有者与含义 |
| --- | --- |
| Provider 身份 | Core 的 `ProviderKind` 标识已注册执行适配器，决定账号与执行能力归属 |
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
  Core --> Registry[Provider Registry]
  Admin --> Registry
  Registry --> Builtin[OpenAI / xAI / Antigravity]
  Core -. 请求扩展 .-> Plugins[Plugin Runtime / 插件进程]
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

图中表示运行时协作，不是 crate 的直接依赖。`backend/apps/gateway` 是网关的唯一组合根，
按 Host → Store → Provider → Core → Admin → API → Worker 的顺序
初始化具体实现。其余 crate 只暴露自己的配置、端口和 Bundle，不自行定位别的实现

## 3. Workspace 边界

| 路径 | 责任 |
| --- | --- |
| `backend/apps/gateway` | 读取顶层配置、连接 Bundle、注册 Provider 与 Worker |
| `backend/apps/plugin-cli`（包名 `codex-proxy-plugin-cli`） | `cpr-plugin package` 校验作者清单并生成平台元数据、资源摘要与归档；内部仅依赖 SDK，不参与网关运行时加载 |
| `gateway-protocol` | 跨层共享的 Responses、Messages 与 CPR 互联线协议、纯协议转换、SSE 编解码与无业务 owner 的解析事实，不依赖其他 workspace crate |
| `gateway-core` | operation、canonical event、请求快照、路由、admission、attempt 协调、交付边界和计量 |
| `gateway-admin` | 管理领域、Key 用量、互联共享查询与上游同步、Provider/Store 端口、审计语义、备份与历史保留策略 |
| `gateway-api` | HTTP/WS/SSE 解码与交付、Admin 与 Key 用量 wire、静态 Web UI；不直接访问 Store 或具体 Provider |
| `gateway-store` | PostgreSQL、Redis、S3/R2、`pg_dump` 适配器；不拥有业务策略 |
| `gateway-egress` | Host 与 Provider 共用的 HTTP / WebSocket 出口选择，按目标应用环境代理和绕过规则 |
| `gateway-host` | 配置加载、日志、HTTP 生命周期、Worker 监督与历史保留任务、系统更新、互联 HTTP 与外部价格源适配 |
| `gateway-plugin/sdk`（包名 `gateway-plugin-sdk`） | 公开插件清单与线协议，独立于网关领域；异步收发通过可选 `io` feature 提供 |
| `gateway-plugin/runtime`（包名 `gateway-plugin-runtime`） | 插件包校验、能力适配、双向 RPC 与发布集合；通过 Host 管理子进程和受管 HTTP |
| `providers/openai` | OpenAI OAuth、API Key 凭据、账号选择、目录、额度和 Responses/Messages/Images/Search transport |
| `providers/xai` | xAI OAuth session、API Key、账号选择、目录、额度和原生 Responses 传输 |
| `providers/antigravity` | 个人账号 OAuth、GenAI API Key 与凭据文件、项目与模型目录、套餐和模型分组额度、原生生成与人工计费，以及 Desktop／CLI 发布资料和请求身份 |
| `frontend` | Vue 管理端与 Key 用量页，仅通过各自身份允许的控制面 API 访问状态 |
| 独立仓库 `codex-proxy-ui` | 管理端与插件页面共用的 Vue 基础组件、纯主题算法和样式，不依赖宿主业务状态、路由或 API |
| 独立仓库 `codex-proxy-plugins` | 官方维护综合示例，依赖公开 SDK，Rust 处理器和已构建页面合成一个可安装包，不随宿主构建发版 |

依赖方向遵守四条规则：

1. Core 不依赖 HTTP 服务器／客户端、数据库、Redis 或具体 Provider；中间件端口使用 `http` / `http-body` 的值和流合同，不包含传输实现
2. Provider 之间不互相依赖，也不决定跨 Provider fallback
3. API 只调用 Core/Admin 抽象；Store 只实现端口
4. 具体实现只在组合根相遇

管理变更的审计动作、实体分类与 actor 投影由 Admin 的类型化操作和审计意图定义。
Store 按端口命令与实际提交结果选择操作、补齐稳定实体标识和物理差异，在同一事务写入配置 revision 与审计记录；
适配器不另定义动作和实体分类字符串，也不为生成审计而在事务外重复读取旧值

`frontend/` 独立管理 Node 依赖、锁文件和 ESLint，根目录不建立前端 workspace。
`modules/ui` 与 `modules/plugins` 是两个独立仓库的可选子模块，不加入宿主 Cargo 或 pnpm workspace，也不参与宿主发行构建。
固定依赖、安装许可与源码联调见[开发指南](development.md)；组件、主题和插件页面的消费边界见[主题架构](theme.md#架构概览)。
Pinia 持久化、登录、路由和业务请求由各应用持有

部署时区由 Host 配置拥有，组合根把不可变的 `DeploymentTimeZone` 传给各模块。
Core 的 `time` 只提供时区与日历边界换算；Admin/Provider 拥有查询范围与调度规则，Store 绑定显式 UTC 边界并维护事务。
API 的时间 presenter 负责部署时区下的日期及事件展示文本，前端不重新解释时区或格式化绝对日期；最近使用的相对时间本地化边界见 [API 页面时间](api.md#页面时间合同)。
持久化、协议传输、排序与 TTL 使用 UTC 时间点或持续时长，不依赖进程、浏览器及数据库会话的本地时区。
请求位置中的时区属于 Provider 请求身份，与部署日历规则独立。配置操作见[部署时区](../deploy/README.md#部署时区)

### 3.1 插件扩展

`gateway-plugin/` 只是目录分组，包含独立 SDK 和宿主 Runtime，不存在聚合 crate。
SDK 定义双方通信合同；Runtime 把插件能力接入既有 Core / Admin 端口，不另建请求引擎或持久化体系。
宿主对包结构、平台和 RPC 封装执行加载校验；宿主范围及能力版本不匹配只提供兼容性风险提示，不统一禁用插件。合同见 [SDK](../backend/crates/gateway-plugin/sdk/README.md)

下图表示运行时协作，不表示 crate 直接依赖；具体实现由组合根注入：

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
| Admin / Store | 制品接受与配置用例 / 事务、版本校验、加密存储与审计 | 缓存目录和进程内状态不能替代数据库事实 |
| Host | 下载、受管 HTTP、子进程容量与生命周期、维护任务监督 | 不解释插件业务协议 |
| [Plugin CLI](../backend/apps/plugin-cli/README.md) | 校验作者清单，生成平台包与摘要 | workspace 内仅依赖 SDK，不构建源码、不安装或启用插件 |

#### 发布与执行边界

本节说明模型扩展的执行约束；配置与发布见[制品、配置与发布](#制品配置与发布)，调用链见[请求组合与设置](#请求组合与设置)，资源回收见[调用资源与状态](#调用资源与状态)

- **模型目录与路由共用事实**：`model_catalog` 的目录贡献保存在发布代次引用中，直接别名由插件负责条目正确性，条目冲突或目标不存在不阻止宿主快照发布。
  请求按顺序取首个匹配别名并直接使用其目标，不递归解析插件别名；Provider、账号权限与目标能力沿原选路流程处理。
  适配模型从同实例受管适配器继承生成协议和静态账号范围，Core 按冻结权限与请求能力收窄候选账号，不改变调度评分、亲和或租约。
  公开列表、详情、客户端目录和受管模型查询复用同一组目录贡献与账号访问范围。Core 保留 Provider 的完整原生对象，在投影通用画像时应用当前账号范围的插件声明。合并顺序见 SDK [模型目录](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型目录)
- **重试由 Core 裁决**：`retry_policy` 只能停止或继续 Core 已允许的恢复路径；绑定按确定顺序委托，故障回退宿主。
  发送、交付、续接、外部副作用、预算和取消限制不进入插件控制面，策略返回后继续复核
- **转换声明不替代正文事实**：中间件在 request 阶段声明具体承担的功能和额外上游需求，逐层继承尚未承担的需求，实际正文与有效需求共同参与选路。
  attempt 阶段拒绝需求声明。没有改写的正文、header 和响应帧在相同网关边界保留原字节与顺序

#### 制品、配置与发布

- **安装意味着完整信任**：只读校验不持久化；上传、URL 和 GitHub 的确认安装记录对精确摘要的信任，
  官方发行导入仍须管理员确认。若插件尚无实例，Admin 以稳定 ID 合并 schema 默认值与适用贡献项 binding：
  配置完整且兼容则启用，缺少必填项或版本不匹配则保持停用；已有实例时不复制配置或切换版本
- **持久化投影与包校验分离**：Admin 定义已校验制品的读取投影，Store 忽略未知字段，可选字段缺失时使用清单默认值；身份、摘要和执行所需事实必填，已知字段类型错误须报错。
  读取和重复安装不重写 JSON，结构与语义变更由数据库迁移管理。包清单和 RPC 封装按 SDK 校验；宿主范围与已声明能力版本参与启动准入，运行就绪仍由实际准备结果确定
- **兼容声明由发行物持有**：Runtime 的 `package/compatibility` 读取宿主声明，Admin 的宿主兼容模型集中比较清单、RPC、宿主范围与已声明能力版本，供启动和升级预检共用；`compatibility` 根据弃用清单生成管理端提示与加载日志。
  Admin 透传这些提示，不持久化倒计时或根据实际字段使用猜测兼容性；`release/publish` 维护[兼容窗口](../backend/crates/gateway-plugin/sdk/docs/manifest.md#接口弃用)
- **一份发布快照**：数据面和管理页面使用同一不可变扩展集合；CLI 复用准备与调用合同，按次读取持久化配置。
  新配置准备成功后才提交发布，在途请求持有旧集合直到结束；管理目标和回调另按当前身份与版本复验
- **集合与实例分别保活**：实例 ID、制品、实例 revision、信任、配置、密钥与绑定均相同且进程就绪时，不同发布集合共享该实例及其注册贡献。
  变更实例有界并行准备，贡献仍按快照顺序组合；配置 schema 的编译结果按制品摘要共享，准备与配置就绪检查共用有界校验容量。
  进程由最后一个实例持有者释放时关闭，弱索引不延长寿命。共享进程保留原握手身份，各次调用仍携带所属请求的冻结计划；显式排空按实例、摘要与 revision 定位
- **发布能力显式实现**：Admin 分别定义准备、运行诊断和状态生命周期端口，完整发布实现必须满足全部合同。
  诊断可以明确返回不可用；状态激活、实例排空与迁移必须由实现显式处理，不以缺省空操作或静默成功代替
- **控制面查询不持有变更资源**：实例查询、静态配置校验、变更与迁移编排分别归属 `instances` 的子模块；提交后发布与迁移恢复共用 `publication` 收尾。
  包检查缓存只保存按不可变制品摘要产生的静态结果，加载与检查不持有缓存锁，暂时性错误不进入缓存
- **启动准入不发布故障占位**：恢复时，不兼容或不可加载实例只保留诊断，不启动进程、不注册贡献或拒绝／委托占位，也不改写启用配置。
  Admin 复核手动确认对应的实例、包摘要与配置版本，Runtime 复核宿主版本、兼容声明和平台身份，只为本次目标实例放宽宿主范围或能力版本检查。
  确认沿本次准备、迁移和发布传递，不持久化；已就绪会话按既有规则共享，新宿主进程重新检查。硬性包校验不能覆盖，未挂载插件的额外认证和拦截停止生效，宿主原生认证继续执行
- **插件故障按实例隔离**：通过准入后的恢复失败将实例及其错误保留在发布集合中，正常实例和原生能力继续发布；
  用户正在修改的实例仍须准备成功才能提交。集合区分进程就绪、可继续服务与需要后台重建，单个进程退出不撤销全部请求快照。
  能力响应无法解码或消费时只结束所属调用，不连带停止共享进程；帧封装、调用关联或传输损坏才终止 RPC 会话。
  故障绑定保留原有作用范围和拒绝／委托策略，入口认证故障不降级为其他认证方式；宿主配置存储与 revision 无法确认时仍停止新请求
- **宿主持有业务事实**：插件返回能力结果，Core 继续决定账号资格、发送状态、标准用量与费用；账号变更由 Admin / Store
  执行版本校验、事务和审计。Provider 由组合根静态注册为 OpenAI、xAI 与 Antigravity；插件停用不删除账号或历史记录，失败的观察回调不改变响应和账单
- **能力开放不承接插件业务**：宿主向插件提供独立、可组合的原生能力，负责类型校验、资源生命周期、事务与审计。
  插件自身的触发条件、跨资源业务关联、策略和流程编排归插件所有；宿主不能因某个插件的使用场景代为实现这些流程

#### 请求组合与设置

- **策略与中间件独立编译**：Runtime 的 `adapter/policy` 负责路由、调度与重试；`adapter/middleware` 负责各挂载边界的选择和组合，协议模块负责单层调用及正文生命周期
- **数据加工走中间件**：Core 的类型化 `compose` 统一维护顺序与单次续体；Runtime 发布时按挂载边界编译有序候选，调用时仅在当前候选中匹配作用域、捕获上下文并拼接续体，协议适配器负责单层 RPC 与资源投影。
  接入按 HTTP、WebSocket 消息、逻辑请求、上游尝试、出站准备和主动服务调用的生命周期边界组织。API 在路由匹配前组合所有公开 HTTP 接口；
  `http` 可改写路径、方法、完整 headers、惰性上传与响应流，也可直接返回新路由结果或接管自定义 WebSocket 升级。
  握手、socket 与断连由 API 持有，会话处理通过原 RPC 资源流保活；HTTP 返回链替换响应时释放未提交的会话。
  原生与插件接管的下游 WebSocket 共用消息组合和取消入口，在默认解析前和实际写入前处理完整消息；读写并发进行，插件调用期间不占用 transport 写锁。
  原生 Responses 在进入消息链前按客户端可见的错误码选择订阅，普通响应帧复用交付校验的解析结果。
  `request` 包裹逻辑模型请求，`attempt` 包裹每次已选号的执行。Runtime 按清单省略无需投递的 RPC 正文，续体持有宿主原文。请求顺序进入、响应逆序返回。
  `outbound` 在原生默认值、隐私处理、序列化及内容压缩之后组合完整请求，续体只准备值，Provider 在整条返回链结束后发送。
  无绑定或未命中当前请求范围时保留原生请求构造，不进入出站准备链。
  它复用本次 attempt 的冻结计划、取消、期限和副作用水位；Provider 不再次应用业务默认值或重写正文，插件负责报文与内容编码的一致性。
  原生 HTTP 客户端的默认行为仍生效，包括 reqwest 对缺省 Accept 的补齐，具体边界见 [SDK 出站准备](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#上游出站准备)。
  HTTP 方法、目标、重复头与原始正文由插件显式替换，仍须符合实际 transport 的格式与端点合同；xAI OAuth 的官方端点和 DNS 策略由其 transport 保留，API Key 使用所选账号的上游地址。
  WS 每轮准备候选 opening 与完整消息，新响应链按 opening 改写区分连接池项；精确续接使用实际拥有该链的连接，不重连或重放以兑现候选握手。
  Cookie 归属读取真实响应或 opening 地址，账号租约、凭据版本、已发送状态和续接事实仍由原 owner 持有。
  中间件读取和改写完整 headers、正文及响应帧，不进行字段裁剪或额外读取授权；响应正文按需读取，转换和改写保留 Core 的交付、取消与结算事实。
  Provider 来源与执行事件快照可由插件读取，包含费用明细、上游观测、会话状态和原始 wire；读取快照不转移计量和资源所有权。
  数据面插件通过受管 HTTP 已发送、无法证明未发送，或进入主动 HTTP／公开服务调用链时，Runtime 把该事实并入 Core 的请求副作用水位，后续不能按
  Provider 的 `not_sent` 结果透明重放；RPC 返回或取消前同步封存未完成的发送，并禁止已关闭调用再分派 HTTP／公开服务
- **身份查询与执行准入分离**：Core 通过 `ClientIdentityPort` 独立提供身份解析和认证，`AuthenticatedClient` 持有身份和冻结权限，模型目录与账号授权直接读取这份事实。
  Runtime 的客户端适配器承接认证与授权查询，模型适配器复用同一身份解析。
  身份快照只按父调用缓存，查询不建立模型执行图；真正发起模型执行时才检查深度、建立执行归属并申请原生资源。
  认证复用原有认证计划与 principal 映射，通用 `InvocationOrigin` 传递父调用来源、取消、冻结计划和副作用归属，认证不依赖模型执行上下文
- **挂起与恢复由共同边界管理**：SDK 在父处理 future 返回 `Pending` 后报告挂起，再次 poll 前等待 Runtime 的执行授权。
  Runtime 的调用表持有唯一准入状态，挂起保留总在途名额；结果接收独立于任务恢复，回调额度持续保留到消费、丢弃或父调用终结。
  并行部分完成可以恢复处理，再次等待时重新归还名额；取消统一收尾，晚到结果与恢复授权不复活调用。
  是否查询事实、是否调用下游插件、等待是否计时分别由能力合同确定，不用来决定执行名额的归还。
  这是一项协作式协议，不分析插件私有线程、锁和业务依赖；资源不足返回明确过载，宿主不重放或补偿插件操作。
  协议与容量见 [SDK 通信边界](../backend/crates/gateway-plugin/sdk/README.md#通信边界)
- **主动 HTTP 请求复用总路由**：Runtime 通过 Core 的 `http::Dispatcher` 调用 API 已组装的路由，SDK 的 `dispatch_http` 与 `next` 共用正文资源池。
  子调用持有父子关联、冻结计划和取消信号，跳过祖先发起实例；模型 request 与 attempt 延续该集合。内部管理请求使用宿主签发的插件身份，审计记录插件与调用来源，普通客户端不能用 headers 声明此身份。
  正文转交后存续至 EOF、显式关闭或父调用取消。组合根持有 Dispatcher，Runtime 只保存弱引用
- **主动服务调用在注册表统一组合**：Admin 按类型登记操作，Core 组合器只负责续体，Runtime 搬运跨进程调用。
  插件与 CLI 主动调用公开服务时进入 `service` 中间件一次；原生 HTTP 接口由总入口包裹，业务方法及其内部调用不重复组合。
  主动子调用继承冻结计划、父子关联和取消信号，无 service 绑定时也保留空计划快照；调用结束回收资源。
  需要可信主体的写入在发起时冻结身份；跨任务执行 `next` 时仍使用发起者身份，不能继承转发者的主体。
  各入口复用原用例，运行设置的整体替换仍使用读取版本做事务内比较，冲突不写入。公开范围见 [SDK 服务合同](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#公开服务)
- **上游适配器是洋葱链终端**：`upstream_adapter` 只扩展内置 OpenAI / xAI，沿原 Provider 的选号、租约及 attempt 中间件进入冷流。
  Provider 解释凭据、恢复账号状态和计算价格；Runtime 绑定账号版本并解析标准事件，Host 负责真实出站。
  普通 HTTP 与账号 HTTP 共用发送、背压、取消和正文回收，账号鉴权先提供默认值，插件可显式覆盖。
  WebSocket 连接续接绑定 Key、账号、凭据版本、实例和代次，不能当作可重排的中间件或全局共享句柄。
  路由、调度、重试和终态观察保留各自端口，适配器不能另建执行引擎或提交最终账单
- **入口设置先形成基线**：`settings::SettingsValues` 保留请求可覆盖的设置事实，编译结果与事实由 `RuntimeSnapshot` 共享持有；读取设置直接借用事实。
  统一 HTTP 入口从同一冻结快照取得设置和插件计划，`RequestSettings` 持有宿主基线、有效快照及显式改写来源。
  Runtime 将插件改写交回同一设置编译器；API 在认证、版本检查与正文解压前传递有效配置，不按业务接口增加设置包装。HTTP 超时由路由终端消费，`None` 清除本次超时。
  OpenAI 的 Fast 设置在 attempt 中间件前形成正文基线；OpenAI / xAI 的插件头修改覆盖账号与画像生成的同名头，不按字段名拦截。
  HTTP 正文的寿命覆盖惰性读取，WebSocket 升级后由独立连接取消信号和冻结发布代次接管，101 响应正文结束不会取消会话
- **模型设置按请求重算**：Key 自身的画像和限额默认值独立保留；`RequestSettings` 统一按宿主默认、当前 Key 默认、插件显式覆盖的顺序解析。Fast 分组默认值在选定账号后计算，请求设置只保留显式覆盖。
  认证、插件使用的 `ExecutionSettings` 视图和执行终端共用该规则。设置改写经过编译后由终端复用结果，截止时间仍相对请求开始时刻计算，不发布全局配置。
  子调用保留显式改写，在目标 Key 作用域重算默认值；Key 限额、Fast 和模型超时的覆盖绑定原 Key，同级调用互不改写。
  原生 Responses WebSocket 每轮从当前快照重新认证，保留握手的显式改写；已经开始的执行不随全局发布改变。具体字段与来源合同见 [SDK 中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#http-入口)

- **正文预算随执行冻结**：Core 将有效正文预算传给路由、调度、重试、attempt 和上游适配器；显式 Key 的模型预检与执行共用绑定快照。
  Runtime 优先读取有效请求设置或执行预算，其余调用读取当前发布配置，注册准备使用编译中的预算。
  组合根在激活 Core 前绑定弱快照读取句柄，不延长发布集合寿命；Host 仅检查调用方传入的实际出站正文预算

#### 调用资源与状态

- **会话只维护一份调用所有权**：RPC `session` 提供调用入口，`calls` 持有唯一调用表、准入转换与终结资源，`dispatch` 负责传输。
  回调入口分别组装原生端口、登记调用作用域和按 SDK 方法常量分派，业务判断仍由所属服务负责。
  运行诊断直接采样调用表和容量资源，不保存第二套运行状态；API 区分期望启用、发布版本和会话状态，缺少诊断时明确返回未知。
  负载只关联当前发布实例，排空版本另行列出；字段语义见 [发布状态](api.md#发布状态)
- **调用预算由阶段合同统一解释**：SDK 定义场景默认值，插件在 `Ready` 声明所需预算，Runtime 与 SDK 解析并冻结到会话；各入口按实例和阶段读取，宿主不提供部署侧业务时长上限。
  注册在进程启动与握手完成后使用自己的预算；CLI 的执行与结果提交共用一次期限，重试委托链共享匹配实例中最长的预算并受请求剩余期限约束，单次调用仍受自身声明限制。
  业务预算不延长进程启动与握手、排队、取消确认、关闭和外部请求期限；声明与默认值见 [SDK 调用预算](../backend/crates/gateway-plugin/sdk/README.md#声明调用预算)
- **资源跟随调用**：账号、HTTP、模型、用量读取、状态和日志回调绑定有效父调用，取消随调用传播。HTTP 与模型 request/attempt 中间件在首个流式响应头交付后，由正文 owner 管理取消与终态，不沿用初始处理期限；网络操作与模型执行各自计时。
  Runtime 与 SDK 以父处理任务的实际挂起和恢复授权管理执行名额，不按回调方法决定是否让出；
  `next` 仅在父任务挂起且没有其他应计时回调时暂停处理预算，暂停覆盖恢复排队。
  执行调度由 Runtime 统一负责，准入和恢复等待使用独立期限；初次排队、总在途上下文和驻留回调各有上限，`next` 与普通回调共享驻留额度。
  流、取消确认与消费方共同持有同一在途租约，执行名额只覆盖首结果前的处理；调用等待与回调有效期共用各端的预算状态，请求总期限独立生效。
  取消发送与确认使用独立期限，由写泵报告实际写出，读泵统一处理确认与超时；在调用表锁内复核超时并设置失败状态，避免确认与超时竞态关闭会话。
  显式 Key 的身份快照随调用保留，每个模型执行拥有独立子调用图与结算；省略 Key 时继承现有模型父请求。页面 Responses 桥复核精确实例目标和 revision
  `frontend_authentication` 使用 principal 到 Key 的映射；公开登录回调的一次性票据用于关联流程，不限制插件回调能力。接口合同见 [SDK 回调](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#宿主资源回调)
- **显式代理独立于账号**：Admin 通过窄读取端口提供当前代理配置与目录，Runtime 只投影选择信息并复用 Host 的 HTTP 发送和调用内流资源。
  按代理 ID 发送时要求代理存在且启用，失败不回退直连；不关联账号凭据版本，也不持有跨请求配置锁。业务流程中的出口选择由插件维护
- **观察合同统一**：`observer` 通过一个类型化 RPC 入口接收完成与实际上游 WebSocket 事件，发布时按事件类型编译独立作用域。完成事件直接携带终态、用量、费用和耗时，不按能力声明裁剪字段；异步投递的并发、队列和载荷有界，观察失败不改变业务结果
- **维护只作用于已发布实例**：`maintenance` 由 Host 监督的 Runtime worker 调用，启用、恢复、配置发布和周期补偿共用对账入口。
  发布通知只用于唤醒，事实始终来自当前快照与数据库；按发布层复用的实例身份保留在途任务，无关实例变更不重启维护。同实例串行，通知合并；自身停用、替换或恢复时取消旧任务，等取消确认或进程退出后启动替代任务。
  自有分组和 Key 按实例、资源类型与稳定资源键登记；Admin 组织用例，Store 在同一事务复核当前启用 revision、
  制品接受事实与归属，并复用原生资源写入、审计和配置发布。无变化不递增 revision；插件不能接管管理员资源，
  成员变更不覆盖账号的其他分组。停用保留资源；删除实例只解除归属
- **版本切换保持数据一致**：同一插件最多启用一个实例；每个实例与制品摘要保存最近启用时提交的配置、密钥和绑定，
  快照与实例修改共享事务，停用草稿不覆盖恢复点。版本切换优先恢复目标快照，否则合并缺失默认值并保留显式设置。
  私有状态按实例、schema 与配置版本隔离，写入使用精确记录版本。
  不兼容升级须停用、排空并完成迁移，再原子提交配置与状态；迁移返回错误时清理暂存状态，恢复旧配置时复核版本，不能覆盖并发修改。
  迁移取消或宿主退出后实例保持停用；Store 在启动和再次迁移时仅回收已无活跃所有者的暂存代次，不自动重放迁移。提交后的状态激活与发布共用收尾入口，回滚也须通过兼容检查

#### 信任与资源边界

插件以与宿主相同的 OS 身份运行，安装者承担插件安全；宿主不提供插件安全沙箱或访问域隔离。
进程、RPC、下载、缓存与回调均有容量和期限限制；Host 提供受管资源，Runtime 负责协议、调用关联与资源生命周期。
RPC 的调用数、队列与流窗口有界，完整载荷没有独立的总驻留内存配额。
下载来源、凭据与代理按目标匹配，网络操作不占用数据库事务，提交前重新校验来源与代理版本

管理页面使用无同源权限的 sandbox iframe，通过固定目标的宿主桥访问已声明路由。
官方插件身份仅来自受信宿主发行物内的封口清单，普通安装不能指定 `builtin`；封口标记不是密码学签名。
宿主更新与回滚校验发行身份，重启前展示启用插件的兼容风险，确认不改变插件启用配置或制品接受事实

安装到使用见 [插件使用](plugins.md)，清单与能力合同见 [SDK](../backend/crates/gateway-plugin/sdk/README.md)，
HTTP 字段见 [插件 API](api.md#12-插件管理)，更新与数据恢复见 [部署说明](../deploy/README.md#插件兼容与发行目录)

### 3.2 Rust 模块组织约定

后端采用目录模块的 `mod.rs` 风格；以下规则由组合根的 workspace architecture tests 扫描全部生产源码与
测试模块树：

1. crate root 作为顶层门面，声明模块并暴露该 crate 的配置、Bundle、端口或稳定领域合同；目录节点使用
   `目录/mod.rs`，叶子模块使用 `名称.rs`，不混用 `名称.rs` 与 `名称/` 两套入口；源码和测试都不保留只有 `mod.rs` 的目录
2. 生产源码不使用内联 `mod name { ... }`、`#[path]` 或 `include!` 隐藏文件归属。`lib.rs` 和各级
   `mod.rs` 是模块门面，负责声明子模块、选择性 re-export 与少量同层协调
3. 子模块默认私有；只有真实的跨 crate 生产合同才能使用 `pub`。adapter/provider 的公开根模块由
   allowlist 冻结，变更必须同步完成边界审计，不能为测试或兼容路径创建第二 owner
4. owner 级依赖保持单向。两个模块互相引用时，应把共享值对象、端口或生命周期能力提升到共同 owner，
   不能依靠同一 crate 内可见性掩盖循环边界
5. 每个 crate 的 `src/` 与 `tests/` 平级，生产源码不承载测试。`tests/` 镜像 `src/` 的模块目录形态：例如
   `src/foo/mod.rs` 对应 `tests/foo/mod.rs`，`src/foo/bar.rs` 对应 `tests/foo/bar.rs`。一个生产模块可以没有
   测试；额外场景测试必须放在最近的生产 owner 目录下。根级 `support` 及其辅助模块和冻结的 crate/workspace 架构场景
   是明确例外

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
| `account` | Provider 账号/credential/quota 值对象、持久化端口与请求级账号选择；`scope` 持有分组、账号目录和冻结账号范围 |
| `policy` | Client API Key 准入、原始 Key 设置与客户端版本策略；只使用账号范围、Provider 身份和基础校验 |
| `metering` | 标准化 Usage、金额、费用估算与费用明细；不表示账号或开票系统 |
| `upstream` | 跨账号、Engine、Event、Error 与 Provider 共用的代理拨号端点、transport 名称、尝试传输档位、发送状态和不透明上游值 |
| `lifecycle` | 取消信号、可选执行截止与租约生命周期、连接注册与 drain 合同 |
| `middleware` | 与领域无关的类型化组合器及单次续体 |
| `engine` | attempt、发送/提交屏障、执行编排、具体中间件与上游适配计划、持久化调用时序 |
| `routing` | 冻结路由事实、请求计划、Provider 只读目录合同、扩展集合身份与保活合同、运行时快照及请求设置派生 |
| `runtime` | 当前快照的发布、读取、revision 订阅与周期对账任务 |
| `settings` | 设置值及纯编译规则；由 `routing` 快照组合并冻结 |

`event` 通过 `validation` / `upstream` 使用基础值，不依赖承载原始事件的执行错误；账号值对象和
选择策略通过 `identity` / `account::scope` 使用身份与范围，不依赖路由计划。`routing` 和 `error` 的
相关公开类型通过 re-export 引用上述定义，类型所有权和 Core 内部依赖归属定义模块。架构测试约束这些叶子依赖，
并检查一级 owner 的显式 `crate` / `self` / `super` 路径与重导出形成的依赖图；它不替代 Rust 名称解析和行为测试

`routing::request_settings` 统一解析宿主与 Key 默认值、显式覆盖来源及请求快照重算，不向全局发布请求改写。
`routing::extensions` 只表达扩展集合的中立身份、静态目录和租约；`engine::extensions` 按冻结身份弱引用索引
具体执行计划，插件 Runtime（`gateway-plugin/runtime`）的 `PreparedSet` 负责强持有计划。请求取得的冻结计划同时保活该集合，旧代次随最后一个使用者退出

Provider 模型能力、目录代次与 `ProviderCatalogPort` 由 `routing::catalog` 定义。快照编译和对账只消费
该只读合同，不反向依赖执行注册表；`ProviderRegistry` 实现目录端口，维护唯一的 Provider
注册集合。已知空目录与查询失败的未知目录保持不同语义，目录替身无需实现请求执行。
Provider 可声明哪些账号提供目录条目，以及哪些账号支持某项操作。Core 按冻结的账号范围筛选目录来源。
对按账号声明的操作，目录和路由都要求当前 Key 有权使用至少一个支持该操作的账号。配置发布复用已缓存的来源事实，
Provider 在实际选号时核对上游资格

客户端原生模型目录同样由 Provider 拥有，通过 `ExecutionService` 和现有 Registry 的只读调用传递。
`routing::catalog` 的原生条目只包含模型 ID 与不透明协议正文，Core 负责冻结账号范围和整对象模型映射，
不解析上游字段；API 负责协议输出，不直接依赖具体 Provider。原生目录失败不会退回通用画像，只有不提供
该协议原生目录的 Provider 才走画像转换。目录读取不创建计量请求或推理 attempt

请求位置、隐私、Fast 和生图的跨层策略见[请求策略与事实](#请求策略与事实)，Provider 目录的刷新与凭据隔离见[账号模型目录](#账号模型目录)

`engine::observation` 统一维护单次响应的用量、费用、时间和响应 ID，并负责重试前清理；协调器继续
独占发送、提交、重试和终结顺序。响应观测与累计费用分别遵守[请求记录](#请求记录与交付)和[Client Key 结算](#client-key-限额与结算)的合同

### 3.4 前端模块职责

`frontend/src` 持有应用状态和业务交互，基础组件与主题算法由 `@codex-proxy/ui` 提供，组件目录与合同见 [UI 组件架构](https://github.com/zyycn/codex-proxy-ui/blob/main/playground/guide/architecture.md)：

| 入口 | 职责 |
| --- | --- |
| `api/modules/` | 页面 HTTP 合同，模块名对应 `views/` 一级目录；复杂模块在同名目录内按功能拆分，业务类型由所属模块定义 |
| `api/types/` | 跨业务模块共享的接口类型，如时间展示与请求位置；不依赖请求实现或业务模块 |
| `api/request/` | 请求入口与插件链；负责会话恢复、重试、错误提示、错误归一化和原始／流式响应处理，页面不重复解释响应信封 |
| `providers/` | 内置 Provider 的标识与图标，以及 `providers/<id>/` 内各 Provider 专属的账号导入格式与身份编辑器；跨 Provider 的编辑协调归共享组件 |
| `stores/modules/`、`router/`、`plugins/` | 应用级登录与界面状态、路由和初始化；服务端数据的权威仍在后端 |
| `views/<页面>/index.vue`、`views/<页面>/components/` | 页面入口与页面内组件；多文件组件通过自己的 `index.vue` 提供界面，私有实现放在组件目录内 |
| `views/<页面>/composables/`、`views/<页面>/utils/` | 页面查询、协调及多个组件共享的流程；页面内共享的纯函数 |
| `components/*.vue`、`components/<组件>/index.vue` | 跨页面共享的单文件或多文件组件，如用量表格、健康时间线、额度窗口和模型限制编辑器；辅助计算及局部交互随组件放置 |
| `composables/` | 请求取消与过期结果隔离、分页、选择、异步动作、目录加载等共享机制 |
| `i18n/` | Vue I18n 实例、三语资源和应用语言策略；从全局 Composer 派生 UI 库语言，不翻译用户数据或远端自由文本 |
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

账号页管理分组、模型限制、并发、代理与导入任务。行操作与批量导出读取服务端返回的账号能力。各 Provider 注册自己的 API Key 表单，复用地址与密钥字段；OpenAI 的 OAuth 传输与逐条 token 导入仍归 `providers/openai/accounts`。Provider 表单持有凭据草稿与校验规则。新增时向页面提交导入文档，编辑时仅提供变更的连接配置

账号图标字段 `components/PlatformIconField.vue` 组合品牌目录与 Provider 默认图标；搜索、网格选择、键盘交互和表单状态由 UI 库的 `ZIconPicker` 管理

运行设置由同一份草稿和配置版本原子保存。通用和平台设置分区组合 `views/settings/components/` 中的控件，备份、定价、客户端版本及隐私规则等多文件组件各自封装私有实现。平台分区按 Provider 展示专属配置，通用分区承载提示词改写、调度、并发与排队、重试、错误保护、凭据刷新、历史保留、全局模型映射及安全与访问设置

全局配置和 Key 覆盖共用 `components/request-profile/index.vue` 的身份编辑流程，各 Provider 在 `providers/<id>/request-profile/` 解释自己的配置字段。定价页按查询接口返回的档位编辑

JSON、原始字节与流式请求共用会话恢复和身份代际校验，身份变化后的迟到结果按取消处理。
流式成功正文由消费方持有读取、期限与取消；交付前失败时，请求层终止底层传输

概览页由 `useDashboard` 查询并刷新数据。主题预览通过 `views/dashboard/components/DashboardOverview.vue` 复用整页布局，两处分别传入接口响应与预览样本。指标、趋势和客户端身份卡片各自解释所需字段。
Key 创建与编辑共用 `useApiKeyEditor` 和 `ApiKeyFormModal`，`useApiKeyUse` 持有创建结果与使用操作的明文，
关闭对应弹窗或页面销毁时清除。
用量表格的列、单元格和展示投影放在 `components/usage-records-table/`，健康时间线及规则放在
`components/request-health-timeline-card/`。管理页面与 Key 用量页共用展示，各自的查询仍使用对应身份允许的 API

`useRequestState` 管理取消、请求序号与失效结果；分页按接口合同分别复用 `usePagedQuery` 或 `useStablePagedQuery`。
`useAsyncAction` 的 `loading` 是动作进行状态，调用方直接使用；接口错误由请求层提示，本地操作错误按动作配置处理。
可由草稿与保存快照比较得到的修改状态使用派生值，不另维护同步标志。
展示字段和业务资格沿用后端事实，数字与持续时长可以在前端格式化，日期与时区合同见 [API 页面时间](api.md#页面时间合同)

Vue 普通管理请求的错误提示由 `api/request/` 请求封装统一负责：优先展示安全信封的 `message`，
缺失或空白时才使用请求层的 HTTP、网络或超时兜底；成功业务码为 `200`，HTTP 成功但业务码失败也会拒绝。
规范化异常保留 `status`、`code`、`requestId` 与 `kind`。页面和 `useAsyncAction` 不重复弹出接口错误；
查询可以保留失败状态与重试入口，本地校验、文件操作、SSE 诊断和成功响应中的业务结果仍归各自 owner

取消或已被新查询取代的请求不弹提示；后台轮询、重启探测等显式使用 `silent`，它只关闭提示，
不吞异常，也不跳过会话失效处理。
批量操作的部分成功汇总、不可逆操作的结果未知等必要业务处理先将对应请求静默，再由业务 owner 提供
一次有上下文的反馈；不得为普通失败重新维护一套消息或业务码映射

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
  E->>P: 一个凭据的一次尝试
  P-->>E: 冷流与原始协议数据
  E->>E: 检查发送与交付边界
  E-->>A: 提交响应流
  A-->>C: JSON / SSE / WebSocket
  E->>S: 幂等费用结算
  E->>S: 异步投递请求观测
```

请求开始时冻结 `RuntimeSnapshot`、Client Key 的账号范围及账号模型政策、模型映射、Codex 客户端最低版本、Provider
候选顺序和调度策略。
运行中的请求始终使用该快照，不拼接不同版本的配置，也不在热路径查询分组关系

模型请求默认不限制总执行时长；插件显式设置的总时限从请求开始计时，Provider 的传输空闲超时独立生效。
Client Key 并发占用、账号调度槽位与请求恢复记录使用可续期租约，不把租约 TTL 当作总执行预算。
账号调度槽位随上游流释放。流返回错误、读到 EOF 或网关终止读取时即触发归还，费用结算与请求记录可继续完成。
Redis 并发租约丢失或无法在有效期内续期时取消请求，避免失去并发约束后继续执行

Client Key 鉴权完成后，API adapter 从有界请求头识别客户端，Core 使用请求冻结的 `RuntimeSnapshot`
检查最低版本，在进入 Provider 前完成门禁。请求头优先级、远程客户端识别与错误合同见[鉴权约定](api.md#1-鉴权与公共约定)

核心不变量：

- 一个客户端请求对应一条 `model_requests`；attempt 是请求内事实，不建立第二张权威表
- Provider 的一次 `execute` 只选择一个 credential 并返回一个冷流；换号、重试和 fallback 由 Core 决定
- OpenAI 的自动恢复限于明确识别的账号、容量、`503 + error.code=server_error`、续接和传输场景；
  其他上游拒绝保留响应与重试提示，交由客户端决策。WS opening 尚未发送业务 payload 也不扩大该恢复范围，明确的 `426` 仍允许 HTTP 回退
- `not_sent`、`sent`、`ambiguous` 是单调的上游发送边界；结果不明确时不能假定上游未收到请求
- OpenAI HTTP 和无续接依赖的 WS 新请求遇到明确未发送的瞬时建连失败时，先在原账号恢复；
  Core 按请求级建连与换号预算为重选保留时间和连接次数，再次建连失败才排除原账号。
  若 Provider 确认账号绑定的代理入口不可达，Core 仅在决定换号后记录其主机与端口；后续选号排除相同入口，不写入账号健康或共享调度缓存。
  没有替代账号时交回原错误；未确认入口不可达时仍可回原账号使用剩余预算。
  Provider 决定恢复传输：HTTP 继续使用 HTTP，WS 按协议重试或回退；
  外部指定账号或换号预算不足时保留同账号恢复，账号与容量拒绝仍按各自的安全重放规则判断换号；
  证书、TLS 协议及配置错误不触发这项建连换号策略，取消和执行 deadline 优先终止等待
- downstream commit 记录不可撤回的首次交付；不可重放事件交付后禁止换号、重试和 fallback
  HTTP 保活可先提交响应头，Core 记录该首字节时间与实际状态，但首个业务批次仍独立提交；
  SSE 注释不构成业务输出或上游已发送的证明，也不改变重放资格
  Core 单独维护重放屏障，仅 Provider 明确标记的可替换前导保留重试资格，仍检查错误分类、续接归属、发送状态、副作用及预算
- API 在最终错误编码出口投影客户端恢复信号；该投影不修改 Provider 上游事实，也不改变 Core 的
  重试与提交边界。具体错误合同见 [数据面接口](api.md#3-模型数据面与模型目录)
- Provider 为有界同账号退避显式选择耗尽动作：允许换号，或返回客户端错误；Core 在既有安全重放边界内执行，按账号维护请求内预算
  上游 `x-retry-metadata: NO_MORE_RETRY` 时不执行这次同账号退避，直接采用已选择的耗尽动作
  该退避消耗总路由预算，与 WS 传输恢复、OAuth 刷新及账号额度冷却分开；具体次数、退避与 `Retry-After` 规则见[容量拒绝与重试](api.md#容量拒绝与重试)
- `RetryThenReturnError` 的终态失败按 Client Key、逻辑线程与轮次写入 Redis，后续同轮次请求命中时跳过该策略的退避重试，直接交回错误；其他恢复策略不受影响
  API 从明确的客户端推理请求提取轮次，Core 不解析协议正文；预热、压缩、内部调用和探测不参与该状态
  标记在失败终态交付前写入并续期；成功终态交付前按请求入场时读取的版本原子清理，迟到成功不能删除较新失败
  Redis 操作使用独立有界等待，读取失败沿用原重试策略，更新失败保留原响应；TTL 到期或状态丢失后重新获得预算，不承诺精确识别客户端重试意图
- OpenAI Provider 与 WS 传输层不暂存前导等待后续事件，正常帧按顺序即时交付；
  Provider 只保留单向推进的重放边界，实际输出、终态或未知事件关闭重放窗口。
  中间件链中的正常事件同样即时交付，但不保留可替换前导的重试资格。
  有效输出交付前的 WS 传输错误可请求有界同账号尽力恢复，即使发送结果不明也保留此恢复意图；
  发送事实与安全重放证明不因此改写。Provider 限定传输次数与续接范围，Core 保持原账号并检查
  取消、deadline、已观测外部副作用及下游交付边界
- 换号预算从运行设置冻结到请求计划，选中账号与上一 attempt 不同时计数；首次选号、同账号重试和
  选号阶段过滤候选不消耗预算。跨 Provider 候选推进与 continuation 排除重放同样受限，预算耗尽后
  以最后一个原始上游错误终态；配置与总尝试上限见[账号亲和与换号](api.md#账号亲和与换号)
- Provider 显式标记的终止拒绝禁止自动重试与传输回退，优先于未发送状态和安全重放证明
- 跨 Provider 只在账号范围和能力都允许，且请求尚未到达上游或已被证明可安全重放时发生
- 观测写入失败不能替换已经确定的客户端协议结果

生成请求按模型目录编译候选；全局模型映射是精确映射，未命中时模型名原样交给候选 Provider。
Responses、Messages、GenAI 和 Chat 保留各自的正文与协议事实进入共用 Generate 执行链。
HTTP、request 与 attempt 中间件处理当前入站协议，endpoint 保留客户端路由。
Provider 选定账号后完成适配，`outbound` 处理实际发送的请求；原生协议和 Chat 转换的职责见[生成协议与转换](#生成协议与转换)

Images 与 standalone Search 是 OpenAI Provider 自有端点：两者都不参与文本模型映射，只在 Client Key
的账号范围确实包含 Codex 账号时生成单一 OpenAI 候选。Images 的图片模型由 Provider 从正文旁路
提取，用于账号模型政策检查，并在中间件改写后复验当前租约账号；不要求图片模型进入文本目录。
Search 的请求身份与正文透传规则见 [OpenAI 透传](api.md#openai-透传)

WebSocket 的根执行携带不解释协议的连接控制端口，Provider 在请求写入上游后绑定原 socket。
API 在响应期间发送控制帧，终态后还可读取原连接事件；空闲读取必须在下一轮执行前取消，
与 Provider 正文消费共用单一有界接收通道。连接 owner 持有控制目标，复用时替换，销毁时释放；
控制句柄使用弱引用，不延长连接生命周期，也不经过全局响应查询、新选号或独立 attempt。
API 暂存的下一轮请求和连接泵接收队列共用容量名额，控制帧处理不取消中间件正在读取响应体的 future

### 请求策略与事实

`gateway-protocol` 从当前协议正文提取 `RequestFacts`，包括工具、模态、推理、结构化输出、原生续接和生图声明。
`GenerateRequest` 在构造或替换正文时重算事实，仅改上下文不重复扫描正文；跨协议转换保留来源请求的能力约束和生图事实。
Core 将这些事实转为路由能力要求与生图权限判断，协议解析不决定是否允许请求

Responses 搜索的强制执行判定、声明选择与联网模式解析由 `gateway-protocol::openai::web_search` 统一提供。
Core 按原始协议提取搜索能力要求，Chat 的 `web_search_options` 同样参与候选筛选；Provider 校验实际目标是否支持声明的搜索选项

运行设置快照编译并共享提示词改写匹配器，按配置顺序索引全局规则和各上游规则，路由计划冻结快照，每次尝试只取所选平台的适用规则。
attempt 中间件提交后，协议层定位系统文本，Core 匹配开头；管理端预览复用同一匹配器。
生成请求命中后同步更新已解析正文和原始 wire 中的目标字符串；计数由 Provider 解开封套，在已解析的计数正文上应用同一套规则。
规则格式与匹配行为见[提示词改写](api.md#提示词改写)

全局请求位置及开关由运行设置持久化，快照仅在开关开启时生成全局覆盖，并随
`RuntimeSnapshot → RoutingPlan → AttemptContext` 冻结传递。Provider 在选定账号后优先应用代理位置，
出站字段遵循[请求位置合同](api.md#独立代理管理--managed-proxies)。请求期间不额外查询全局设置，配置发布不改变已开始请求的全局值

隐私规则合同及编译端口由 Core 定义，OpenAI Provider 拥有路径、正则和承载结构的解释，Admin 的保存校验与样本预览复用同一实现。
Store 将策略与设置 revision 原子持久化；编译结果随快照、计划及 attempt 冻结，未改变策略的请求设置覆盖复用已编译对象。
规则在宿主请求头和 WS metadata 投影完成后作用于本次出站副本，重试及传输回退从原请求重新构造，避免重复替换。
工作区匿名化与账号隔离使用同一个选定 lease，将改写前解析的 Client Key 作用域会话标识与既有账号身份摘要共同冻结；换号同步更换化名，同账号重试保持稳定。
账号身份复用连接与续接隔离的定义，不依赖可被规则修改的出站字段、轮次或访问令牌；派生结果不持久化，关闭隐私策略不影响既有账号隔离
每条规则跨承载副本原子提交；发送前拒绝携带 `NotSent` 和禁止重试标记。被规则改写的握手头参与 WS 池身份，防止复用旧值，
关闭策略不进入改写管线。字段与执行限制见[隐私策略 API](api.md#隐私策略)

Fast 分组配置由 Core 随账号目录冻结，选号后通过同一账号范围解析器合并当前 Key 授权该账号与模型的启用分组策略。
请求设置中的显式 Fast 覆盖优先于分组策略；未覆盖时，换号按新账号重算，仍使用请求开始时的快照，不读取新的全局配置。
档位优先级与字段合同见[账号分组 API](api.md#6-账号分组)。
OpenAI Provider 在选定账号后、attempt 中间件前应用顶层档位覆盖，HTTP、WS 与重试共用；上游适配器取得同一账号与模型的有效策略。
该策略不改变选号、会话亲和或共享原始请求；每个新 WS 请求重新取得当前策略。
WS 路由提示属于握手，连接复用时不重发；档位变化不重建连接或打断 `previous_response_id` 续写，
各帧正文及计费仍使用本次请求的最终档位

协作子代理权限随同一快照冻结。API 识别 Codex 协作请求，并按 Key 投影原生模型目录的协作能力。

生图权限由 Core 随 Client Key 的账号范围冻结，绑定分组中禁止优先，禁用分组仍贡献限制。
执行入口在路由与准入前拒绝生图 operation，attempt 中间件提交最终 operation 时再次校验；
拒绝使用统一 `PolicyDenied`，发送前失败标记为 `NotSent` 且禁止重试，不改写原始工具声明。
识别复用 operation 的生图语义，跨协议翻译保留原始生图事实；普通图片输入不视为生图。
字段、默认值与协议边界见[账号分组 API](api.md#6-账号分组)

## 5. Provider 与协议边界

Core 独占路由、重试、交付事实与结算，只理解 `Operation`、能力要求、Provider 候选、稳定错误和 canonical event，
不读取 Provider SDK 类型。Provider 独占 credential schema、OAuth、账号选择、模型目录、额度投影、上游身份与 transport，
负责选中账号的协议适配、隐私规则解释与执行，以及账号隔离

三个内置 Provider 分别在各自的 `lib.rs` 构造 `ProviderBundle`。组合根从这一组 Bundle 注册执行器、管理端口和后台任务。共同职责使用一致目录：

| 目录 | 职责 |
| --- | --- |
| `admin/` | 适配管理端口，投影展示合同 |
| `billing/` | 内置价目、支持档位与费用计算，管理端口和执行路径共用 |
| `credential/` | 凭据与账号级 `catalog`、`quota` 服务 |
| `profile/` | 请求身份、版本选择与官方发行资料 |
| `provider/` | 推理执行和 worker 装配 |
| `transport/` | 出站协议与上游响应采集 |

数据面入口位于 `gateway-api/src/data_plane`，按协议、客户端扩展和平台专属端点划分职责：

- `responses`、`chat_completions`、`messages`、`genai` 拥有各自协议入口，生成与计数共用 `generation` 的执行交付、取消传播和连接生命周期
- `codex` 拥有客户端模型目录投影、Guardian、子代理与轮次身份解析，Responses 入口组合这些扩展；Responses 同时服务 OpenAI 与 xAI，不绑定某个 Provider
- `antigravity` 识别桌面端和 CLI 的模型发现请求，按上游声明筛选聊天和生图模型并排序；Core 提供权限范围内的目录来源，GenAI 入口保留原生模型对象并分页
- `openai` 聚合当前绑定 OpenAI Provider 的 Images、独立 Search 与 Live 入口，通过 Core 端口调用上游能力；账号认证和上游传输仍由 Provider 拥有
- `headers` 拥有数据面入站业务头与响应头边界，各协议直接使用公共头处理；跨协议 HTTP 规则和重试时间解析归 `gateway-protocol/http`，OpenAI/Codex 私有响应头分类归 `gateway-protocol/openai/headers`，API 出口组合两者

### 生成协议与转换

`gateway-protocol` 的 `openai/`、`anthropic/`、`genai/` 保留原生解析；
`chat_completions/{responses,messages,genai}/` 分别直接映射请求、完整响应和流事件，不借另一平台协议中转。
原生请求只匹配声明同协议能力的候选，Chat 由 Provider 选定账号后直接转换到目标协议

原始入口协议独立于转换后的正文协议，转换时保留来源与原始能力事实，不能从客户端头、User-Agent 或目标正文推断转换资格。
内置转换只能从 Chat 来源调用；显式插件仍按其能力声明与中间件合同运行

Chat 的角色、公共字段结构与交付选项由 `gateway-protocol/chat_completions/request` 统一校验，目标转换器只补充可表达性与映射规则。
选路事实只读取协议声明位置，不递归解释 schema、工具参数或扩展字段

Chat 响应在 Core 的响应中间件阶段之间直接转换。转换器只保留本次响应身份、增量状态及工具名称映射，
不持有输入历史、账号、连接或调度状态，也不增加账号级签名缓存或对话副本。
正常 EOF 时刷新最后内容块并发出终态，尾部用量先于完成事件交付；错误和取消不合成成功终态，转换状态随单次流释放

API 的 `chat_completions/` 负责入口和 Chat 交付校验，复用 `generation/` 的提交、取消与终结生命周期。
Chat 的 finish 与 usage 等待执行终态确认，终结失败不得先交付成功结果。
字段合同见 [Chat Completions](api.md#chat-completions-请求)和 [Messages](api.md#messages-请求)，插件视图见 [SDK 请求中间件](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#模型请求与-attempt)

### GenAI 目录与原生传输

Antigravity 的 `credential/catalog` 持有与凭据版本绑定的项目与模型观测，`credential/quota` 管理额度快照。凭据续期后的目录修复由 `provider/workers` 编排。管理端连接测试固定账号；OAuth 使用该账号的授权项目，API Key 直接请求配置的 GenAI 地址，停用账号仍可接受探测

GenAI 从 URL 解码模型和生成方法，要求候选模型在原生目录中声明对应协议。Core 在 Key 的账号范围内匹配能力，Antigravity OAuth 将选中的 GenAI 请求封装为 Cloud Code 上游请求，API Key 直接请求公开 GenAI 路径

GenAI 模型目录复用 `ExecutionService::client_model_catalog`，由 Antigravity 提供完整的上游模型对象，Core 处理账号权限、来源选择和别名。
API 通过原生操作能力筛选可执行条目，适配 GenAI 外层协议；AGY 列表按上游聊天和生图声明筛选、排序，详情和直接调用仍使用完整的授权目录

Antigravity 按账号声明生成与输入计数能力。API Key 账号支持的方法来自上游目录的 `supportedGenerationMethods`。
Core 按客户端可用的账号筛选每个方法，选号时再次核对所选账号的声明。
计数复用选号、中间件及资源释放流程；OAuth 调用 Cloud Code `countTokens`，API Key 调用原生模型的 `countTokens`。
计数响应不产生生成用量或费用事实，失败不切换为本地估算

Antigravity 目录声明原生 GenAI 和 Chat 转换能力，Responses、Messages 不借用 Chat 能力进入该平台。
`provider/chat.rs` 装配 Chat ↔ GenAI 直接转换；`transport` 负责 Cloud Code 封装、原生 wire 与调用事实，
OAuth 原生生成与计数前置冻结画像的系统提示，普通 Chat 使用转换后的系统指令。API Key 使用公开 GenAI 请求和响应，不附加项目、画像提示词、Cloud Code 会话字段或签名修补

OAuth Cloud Code 中 Claude 原生生成的缺失工具 ID 配对，以及 Claude／Gemini 原生签名封套识别和跨家族思考历史清理由 Antigravity `transport` 持有。签名处理并入请求字段编辑，兼容或未知来源的历史复用原始内容，响应不改写签名；不增加会话缓存或改变 Core 调度。处理边界见 [Antigravity 客户端原生生成](api.md#antigravity-客户端原生生成)

Antigravity 的业务头使用 API 保留的不透明多值字节，transport 统一执行账号身份、HTTP 传输及切号追踪头过滤。选号阶段从原会话绑定和 Core 的账号归属冻结切号事实，认领冲突后重新读取，不从重试排除集合推测归属

推理 HTTP 客户端按账号、凭据版本、代理和 UA 隔离，最多缓存 64 项并按最近使用淘汰；在途请求持有独立客户端引用，令牌、项目和系统指令不随连接池缓存

Antigravity 的 Cloud Code 传输按下游生成模式选择普通 JSON 或 SSE。HTTP 非流式调用使用 `generateContent`，SSE 和 WebSocket 使用 `streamGenerateContent`，Chat 搜索使用普通 JSON

Cloud Code 连接使用 rustls 与 HTTP/1.1，gzip 协商和流式解压由本 Provider 持有，不启用会影响其他 Provider 的 reqwest 全局压缩特性。解压后的流继续遵循控制面和推理消费方的大小限制、取消及截止时间

### 连接与上游身份

Responses 下游连接的心跳和退出由 API 拥有，每条 WS 使用独立取消信号，沿 Core 的 `ResponseControl` 传到 Provider 请求上下文。
单轮执行结束不取消连接生命周期，连接退出则取消当前执行及仍归它所有的上游资源；API 不直接调用具体 Provider 清池。
OpenAI 的连接池监督该取消信号，按当前归属保护绑定连接；精确续接接手 socket 时撤销旧控制收发并转移归属，旧客户端不能消费新响应或清理新 owner 的连接。
重新绑定或切到 HTTP 时移除失去用途的旧连接，失效 reservation 不能重新归池。
普通空闲期限复用池槽位的 `idle_since`，只在归池时重置；心跳不刷新业务空闲，建连与在途不参与空闲回收。
回收先移出可复用集合，再在锁外有界关闭并等待 pump/socket 释放，物理容量随 socket 归还；批量关闭并行执行。
上游转发等待下游消费时仍响应连接取消和停机；终态先完成连接归还或销毁，再交付下游。
Codex OAuth 上游 WS 在首个请求写入后记录搜索声明，握手完成但尚未发送请求的连接仍未初始化。
后续首次声明搜索时，连接池回收不兼容的原连接；普通新链重新建连，连接内续接交由客户端完整重放。
该判断共用于 HTTP 与 WS 入站，不修改客户端工具声明，也不保留对话正文。
协议合同与运行参数分别见 [Responses 传输](api.md#websocket-与上游传输)和[部署与运维](../deploy/README.md#公网访问)

OpenAI Provider 按 Client Key、所选 OAuth 账号和父响应 ID 关联 WS 握手的路由 Cookie 快照，
只供 Guardian 使用，不参与选号或写入账号凭据。进程内最多保存 4096 个父响应，保留 30 分钟；
缺失或失效时按普通上游路由执行。transport 负责 Cookie 有效期和同 origin、同端点路径约束，
连接池按快照身份隔离审查连接；复用父连接不会重新计算 Cookie 有效期，Cookie 到期不强制关闭已建立的审查连接

OpenAI OAuth 的连接、续接状态、Guardian 路由 Cookie 和头像缓存按本地账号、上游用户与工作区隔离，同号令牌续期不改变归属。
Responses 的轮次路由 token 由客户端回传，OpenAI Provider 只在明确换号时清除。
选号和 response ID 的归属校验独立于该 token

### 账号协议与字段适配

OpenAI 的 OAuth 与 API Key 共用现有账号和事务。API Key 的 Base URL、密钥、上游协议和传输策略属于 Provider 凭据 JSON，
随 credential revision 更新；普通详情只投影非敏感连接设置。API Key 目录按账号和凭据版本隔离，
标准 `data` 模型列表通过通用画像输出，完整 Codex `models` 目录保留原生对象。通用账号层按 Provider 提交的
credential state 调度，不以是否存在上游用户 ID 推断可用性；OAuth 未完成身份投影时由 Provider 保持 `unknown`。
状态恢复和未补齐身份的凭据轮换保留 `unknown`。
账号图标是通用展示设置，保存在 `provider_accounts.platform_icon`，由账号导入和编辑事务写入。
未设置时显示 Provider 默认图标；连接地址、凭据刷新与重新授权不改变选择，Provider 和插件凭据合同不承载图标设置。
OpenAI API Key 默认使用 Responses 协议和 HTTP/SSE，Responses 可选 WS 优先，Messages 只支持 HTTP。
协议和传输资格在选号阶段验证，WS pool 与 continuation 按凭据版本隔离。
Responses API Key 与 OAuth 共用原生请求与响应链路；Messages API Key 使用独立 HTTP transport，
在同一 Provider 的账号租约内执行生成和输入计数，不进入 Images、Search、Live 或 Responses 原生续接路径。
OpenAI 模型目录用于发现与原生 Responses 账号资格筛选。
目录与账号白名单的优先级见[路由与账号范围](#6-路由账号范围与-continuation)

- Responses 同协议执行是透明边界。正文兼容、身份归一和显式请求策略之外的业务字段保留原始语义；
  同协议业务响应使用原始 wire，只有 Chat 调用转换器；客户端错误兼容与原生续写额度恢复按明确例外处理，见 [OpenAI 透传](api.md#openai-透传)。
  `transport/correlation` 在出站副本上按本次安装身份统一映射关联标识。
  Responses 的账号归属判断及换号头部清理由 Provider 统一执行，各传输消费同一出站请求。
  安装身份独立于 UA，派生规则见 [Key 客户端身份](api.md#key-客户端身份)。Live 沿用引导时冻结的种子。插件通过中间件生成并保存身份、改写关联字段
  内部选号、亲和、连接池与本地诊断继续读取原始身份；具体字段边界见 [API 协议](api.md#请求头与身份)
  canonical facts 从同一数据旁路提取，用于路由、恢复判断、观测和计费。
  WebSocket transport 按完整文本消息交付，wire 同时保留原文与可选解析视图；同协议出口使用原文，
  SSE 转换只发生在需要该表达的出口。插件未改写的封套继续携带原始文本，观测失败不否定交付。
  非流式 Responses 由 API 聚合 wire：终态省略或清空 `output` 时，使用同一响应的 `output_item.done`
  按 `output_index` 还原完整输出；已有非空终态输出不改写。完成项缺失或冲突时在下游提交前拒绝，
  不凭 canonical 增量补造内容，也不让 SSE/WS 转发额外保存整份输出
- Messages 上游只使用所选账号的 API Key 认证与 Anthropic 协议头，不继承 Codex OAuth 身份。
  Messages 原生 SSE 交付原始帧，canonical facts 旁路提取用量、终态和错误；Chat 转换状态由单次响应独占。
  输入计数通过 CountTokens operation 复用准入、账号选择、租约与终结链，由 Provider 决定调用官方原生计数或本地 tokenizer。
  本地估算不创建生成请求、不记录上游发送或伪造上游用量；精度与多模态边界见 [Messages 输入计数](api.md#messages-输入计数)
- Responses、Messages、Images 与 standalone Search 的业务扩展头保留原始多值字节。API 负责剥离鉴权、账号身份和 HTTP 传输字段，
  并提取会话语义；`gateway-protocol/http` 分别提供传输头和下游环境头分类，后者由 OpenAI 与 xAI Provider 选择应用，
  不参与 API 入站通用过滤，也不包含厂商身份、会话别名或正文策略。客户端兼容规则集中在
  `providers/openai/src/compat/`，与上游缺陷补偿统一管理：`headers.rs` 组合下游环境分类与 Codex 已提取语义的头部别名，
  `request.rs` 管理参数过滤、缺省值及请求形状适配；兼容基准为 Codex Core/Desktop 请求协议。
  `search_history.rs` 处理搜索历史缺少工具声明的临时补偿。
  `compat` 只消费请求正文和协议头，不依赖 Provider 或 transport 的执行实现，不持有身份、会话或连接状态。
  Provider 在 `transport/request.rs` 解码不透明头时组合兼容、身份与 HTTP 规则，
  同时调用不依赖账号的正文兼容规则。非官方客户端及跨客户端历史回填兼容的入口，
  由 Provider 在选定 Codex/OAuth 账号后、HTTP/WS 分流前调用；API Key 上游跳过该入口。
  长期协议适配与临时缺陷补偿按文件区分；临时补偿注明外部依据、适用范围和移除条件，直连验证修复后清理对应规则与合同场景。
  `transport/headers.rs` 负责上游身份保护和官方头组装。
  会话别名只规范化请求头，不清除正文身份字段；未知业务扩展与响应诊断头不受影响，字段见
  [Responses 合同](api.md#3-模型数据面与模型目录)
- Live 共用 OpenAI 的头部身份、下游环境和传输边界，业务扩展不使用固定白名单。
  引导、sideband 与 hangup 由 Provider 在选定或加载钉住账号后统一处理出站关联标识；
  API 保留原始入站事实，Core 只传递头值字节和通话归属，具体合同见 [Codex Live 语音通话](api.md#codex-live-语音通话)
- xAI 原生通过 HTTP/SSE 使用 Responses 协议，保留原始响应与 SSE，并旁路提取调用事实。
  `provider/chat/` 仅为 Chat 装配直接转换；原生路径不模拟 Codex 工具、compaction 或推理历史。
  上游结构化错误的 message/code/type 可以透出，账号指纹先脱敏
- response ID 是不透明 UTF-8 bytes，不假设 UUID、固定长度或跨 Provider 可复用
- OpenAI 与 xAI 用户身份选择由 PostgreSQL 保存，Core 在 `FrozenAccountScope` 中按 Key 整体覆盖通用选择，
  以 Provider-owned 不透明对象沿路由计划传递；执行会话复用首次解析结果，使重试不受发布更新影响。
  各 Provider 唯一负责默认值、校验、版本来源及 UA 生成，Admin 提供管理和生效预览。
  首次初始化使用 Provider 内置默认值。
  官方发布资料与用户选择分开：OpenAI 在 Redis 按 Provider、客户端、平台、架构隔离可重建版本缓存，
  离线版本、制品身份及预设环境默认值集中在
  [`profile/baseline.rs`](../backend/crates/providers/openai/src/profile/baseline.rs)，由发布检查与预设解析共用。
  Desktop 完整制品元组原子更新。CLI 的 TUI/Exec 入口共用官方 CLI 版本资料，Provider 在一次身份解析中
  生成一致的 UA、入口后缀与配套请求头，后台更新不修改用户选择的运行环境。
  完整自定义 UA 经 Provider 校验后原样传递，配套头统一解析；固定和自定义配置不受后台更新影响。
  OpenAI Provider 按 Key 种子、Key ID 与账号 ID 派生出站安装身份；未配置种子时使用账号身份，不改写账号凭据。
  普通连接按生效身份匹配，精确续写固定原连接与身份；配置合同见 [Key 客户端身份](api.md#key-客户端身份)。
  OpenAI 账号目录发现和定时预热每轮读取并解析一次当前全局画像，查询版本和请求头使用同一快照，不接受 Key 覆盖。
  管理端连接测试从本次发布快照携带全局画像，经 Provider 解析后冻结为探测身份。
  xAI 以内置版本为基线，在进程内更新 Grok CLI 发布资料。各平台后台操作的身份来源见[凭据、额度与主动重置](#凭据额度与主动重置)

xAI 原生 Responses 保留原始 SSE 帧，只旁路提取生命周期、用量和费用；首字时间直接观察原始增量，不维护 canonical 内容块或工具参数状态。
Chat 从同一原始 Responses 事件生成客户端响应，将 custom 工具包装为 function 输入，并在直接返回 Chat 时还原。
客户端原始请求头先过滤共享分类识别的反代来源及浏览器、SDK 环境，业务扩展头保留多值字节；受信中间件的显式改写独立遵循插件合同。
鉴权、账号身份和客户端画像由所选 OAuth 账号重建；会话和分组身份按 Client Key 隔离，明确换号时清理已识别追踪头。
出站 TLS 按 Grok 1.0.92 固定 AWS-LC、混合密钥交换和签名协商范围，不依赖进程全局加密实现；HTTP/2 初始流窗口为 2 MiB、连接窗口为 5 MiB。
原生续接仍固定创建它的账号，续接状态只记录账号和上游 session ID，不保存输入、输出或 instructions。
历史由客户端持有；续接失效时返回 `ClientReplayRequired`，由客户端提交完整历史开启新链，不在网关拼装或自动重放。
`store` 和原生工具声明遵从请求及上游默认，不为其他 Harness 补写或重建

### Codex 原生生图与认证

管理端导出的 Codex 配置使用代理 Bearer 密钥，并声明服务端托管账号认证。
客户端据此开放原生生图工具，图片生成和编辑由 Images 路由处理。
这只解决客户端能力识别；模型能力、客户端限制和上游账号的实际生图权限仍分别检查

`X-OpenAI-Actor-Authorization` 是客户端能力标记，不是账号凭据。API 解码和 OpenAI Provider
都过滤该 header，网关继续校验 Client Key，上游认证由服务端账号产生。
客户端配置示例维护在 [部署文档](../deploy/README.md#客户端配置)

客户端到代理与代理到上游的传输选择相互独立。客户端的 `supports_websockets = false`
不禁止 Provider 使用上游 WebSocket。OpenAI Provider 按线程维护 WS 失败预算，消息大小上限随上游
物理连接保存。超限回退需要完整重放时，OpenAI 在终态事件上提示下游重连。
API 确认成功写出、完成结算且入站队列空闲后关闭连接。响应终态前的 Close 1000 仍视为失败，
后续恢复请求成功也不改写原失败请求的结果

## 6. 路由、账号范围与 continuation

Client Key 与账号分组形成授权范围：

- 普通 Client Key 没有分组关联表示 `AllAccounts`
- 有关联时冻结各启用绑定分组的成员和模型规则。每个模型分别取允许它的组内账号并集，再叠加账号自身模型限制。选号、重试和目录展示共用这一范围
- 已绑定分组为空或全部禁用时得到空池，绝不回退为全部账号
- 分组可以包含多个 Provider，账号也可以属于多个分组

开启 CPR 互联共享的 Key 必须显式绑定分组，删除最后一个分组后保持空池。推理沿用组内正常的账号选择；
只读导出按 Provider 声明核对冻结和当前的直连认证类型。OpenAI 和 Antigravity 接受 OAuth 账号，xAI 接受 OAuth 和 API Key 账号

Core 按映射后的模型冻结 Provider 归属：已知模型只在明确声明该模型且能力匹配的 Provider 中路由，
再应用账号授权、模型政策和请求约束；账号不可用或所属 Provider 被排除不能扩大归属范围。
同名模型的多个所属 Provider 保持标识顺序，重试仍受发送与重放安全边界约束。
未被任何目录识别的模型只有一个 Provider 透传候选时才交由上游验证，多个未知候选不按名称顺序猜选平台。
OpenAI Provider 在选号时排除 Grok 模型的 ChatGPT OAuth 账号，API Key 兼容上游仍可透传

Provider 可从上游目录声明模型分组的推理档位、目标型号和来源账号。Core 使用协议层提取的显式档位解析目标，再按目标型号收窄账号范围并检查权限；目录展示复用成员的授权事实，不从模型前缀推测分组或默认档位。Antigravity 保存上游分组声明，完整型号不参与分组改写

账号选择综合启停状态、credential/quota 事实、Redis cooldown、并发上限、权重和会话亲和。
默认账号并发上限为 `0` 时表示无限；账号独立正数上限仍优先，未设置则继承默认值。
无限并发只跳过并发上限判断，保留在途租约计数及其他准入约束；含无限账号的容量不投影有限占用比例。
`account::AccountModelAccess` 拥有管理员模型政策的校验与精确匹配语义，存入账号行的 `model_access_json`，
由 `RuntimeAccountDirectory` / `FrozenAccountScope` 随配置快照冻结。Provider 在额度、亲和与租约之前
按映射后的上游模型筛选账号；重试和 fallback 使用同一冻结政策。上游目录和凭据不承载或改写该政策。
客户端目录的政策过滤判断范围内整个候选池，原生模型对象仍由 Provider 独占解释

OpenAI Provider 的账号资格模块统一解释请求类型、认证与套餐限制，Images 和 Live 共用 OAuth 套餐检查。
资格检查复用账号持久事实，在获取租约前与冻结的模型黑白名单共同过滤候选；亲和与重试沿用同一检查

原生 Responses 在评分、亲和和租约前检查冻结的账号模型政策。OpenAI 账号白名单精确命中目标 ID 时允许上游验证，
其余原生 OpenAI 请求按来源账号、凭据版本和套餐匹配最近一次成功的目录，排除未列出的模型。大池可在读取账号时按目录摘要筛选，白名单和受管适配器由选号时单独判断。
xAI OAuth 按套餐读取有效期内的目录缓存，API Key 按账号与凭据版本隔离目录。两者在没有对应目录时保留上游验证，选号不请求上游目录
xAI 的 OAuth 套餐目录保持严格一致；与独立 API 目录合并时，同名模型只保留共同确认的元数据，分歧回到上游验证，实际选号仍核对账号目录

原生 OpenAI Responses 按结构化错误码 `model_not_found` 识别模型拒绝。状态码缺失或为 400、403、404 时，将账号、凭据版本与上游模型的组合冷却 30 分钟。错误消息文本不参与判断。
该反馈不冻结整个账号，不改写管理员模型政策，也不占用 WS 传输恢复预算；重试仍遵守交付边界与原生续写固定账号约束。
管理员诊断旁路目录资格与模型拒绝冷却，OpenAI 的受管上游适配器不继承这两项原生限制

OpenAI 原生 `turn_rate_limit_exceeded` 复用账号、凭据版本与上游模型的冷却合同，等待期限从错误发生时起算。
模型冷却只参与匹配模型的选号，普通成功反馈不清除；当前失败的重放边界不变，已有会话沿用亲和和排队策略，等待时长见[容量拒绝与重试](api.md#容量拒绝与重试)

账号编辑在一个事务中更新调度事实，批量更新只应用显式提供的字段。导入与首次 OAuth 可携带统一账号设置，由 Admin 传递给 Store，
与凭据在同一事务中提交；Provider 仍独占凭据解析。未附带设置的导入、重新授权和后台刷新保留已有分组、
权重、并发与模型政策。模型政策变更推进配置 revision，不推进 credential revision。管理端导入和账号编辑共用设置表单，凭据输入独立于设置

### 智能调度

账号每日排班随配置快照发布。关闭排班后保留班表，所有账号沿用默认调度。每次选号按部署时区判断个人和所属分组班次的并集，跨夜班次在午夜连续生效。未加入任何班表的账号与在班账号共同参与既有权重和容量选择；已加入但无有效班次的账号停止接新会话。启用提前下班时，只有具备可信上游日额度百分比的排班账号受阈值限制

下班后的旧会话在下一次请求按全局策略保留原账号或重新选号；仅有缓存偏好不构成会话绑定。原生续接仍受状态归属约束，不能将增量输入发送到其他账号。账号健康、模型权限、客户端范围和并发限制继续参与判断

Core 定义、校验并统一拥有评分规则，内置选号与诊断复用同一函数；Store 随运行设置和配置 revision 原子保存，
快照编译器将其纳入 `AccountSelectionPolicy`。智能调度混合各项评分，近似最优容差随立即选号的有效系数总和缩放

- 额度重置按 5 小时、周、月分别评分。Provider 复用已有额度快照的周期分类，只投影账号通用窗口。每个周期取最近的未来重置，以周期的七分之一为尺度 `H`，得分为 `H / (H + 剩余秒数)`。三个周期按所配系数取加权平均，缺失、未知或过期不加分，分母不随账号变化。两种调度策略复用这一规则，分别保存窗口系数
- 智能调度的窗口系数全为 0 时，重置不参与评分及容差计算。额度调度只按独立窗口系数比较重置分，严格选择最高分，不参与近似同分轮换；全零时沿用最早有效重置时间排序。同分继续按并发占用、上次使用时间和账号 ID 决定，资格、权重层和亲和约束保持在策略排序之前
- 排队系数只在选择等待队列时结合其他评分和进程内实时等待人数，不影响立即选号分数与容差；系数为零时选最短队列。
  `ConcurrencyWaitQueue` 在同一锁内读取队长并入队，保持已有位置、同级 FIFO、取消回收、容量和共享等待预算；Provider 传入候选须已限定续写范围
- 当前并发与同模型最近 60 秒请求分别形成负载压力，由 `loadWeight` 加权后参与总分，再筛选近似最优集合并轮换；[评分尺度](api.md#智能调度)不代表上游频控阈值。选号、等待队列与诊断复用同一评分函数，前置资格、权重层和可用亲和绑定保持优先
- Core 的 `AccountFeedbackStats` 按 Provider、账号和模型维护 60 个秒桶，记录每个 attempt 首次确认发送时的开始时间；响应片段和最终结果不重复累计，明确已发送的失败也计数，未知或未发送不计数。尚未确认发送的在途请求仍由当前并发负载反映
- 选号只读取进程内计数，按需推进窗口并定期清理过期键，诊断输出 `recentRequests`。Core 的快照任务由 Store 装配并交给 Host 监督，按 1 秒间隔合并保存到 Redis，快照 TTL 为 120 秒，替换写入不重复累加
- 启动接收请求前恢复一次快照，按停机时长剔除超过 60 秒的桶，墙钟回拨时重新积累。恢复失败不阻断启动，后台保存失败由监督器重试，选号继续使用内存；每次存储等待最多 2 秒，关闭时尝试补刷，异常退出可能丢失尚未保存的统计
- 健康分按已发送尝试的结果计算账号级平滑失败率并随时间衰减；明确容量拒绝的平滑权重为 0.4，其他可计分失败和成功为 0.2
- CPR 互联的观测只进入现有额度分：当前连接 Key 的新鲜预算耗尽，或请求模型完整覆盖的账号池明确耗尽时降低分数。
  单个账号的原生窗口可提供剩余比例，多账号窗口不合并成池百分比；未知、过期和覆盖不完整的观测保持中性。
  数据面只读 Provider 的本地缓存，不触发远端查询，不修改真实冷却、权重、并发、亲和或账号可用状态
- 插件显式选号使用候选校验和实际亲和结果；过滤后委托沿用内置评分、权重和亲和，过滤结果同时约束重选与等待。
  临时容量阻塞与策略排除分开，全部过滤直接拒绝请求，后续评估不继承上次过滤结果

字段、默认值与可配置范围见[智能调度设置](api.md#智能调度)

### 原生续接与会话亲和

Continuation 受原请求的 Client Key、账号范围、Provider 和发送/交付边界约束：

- native continuation 固定创建它的 Provider 与账号
- OpenAI Provider 在发送前按上游握手声明的消息大小上限检查最终出站帧，新链可选择 HTTP；超限的 connection-local
  续接和已标记为需要重放的 HTTP／WS 增量返回 `ClientReplayRequired`，由客户端重发
  完整历史。预检拒绝先释放连接及租约，不消耗 WS 故障预算；Provider session state 只携带元数据，不保存 transcript
- Codex OAuth 的 HTTP 全量历史由独占租用的上游 WS 比较。连接只持有上一轮的响应 ID、项数和绑定 Client Key 与请求属性的前缀摘要，随连接回收。请求属性采用 Codex 的续接字段集。历史项按 Codex `ResponseItem` 及嵌套内容的回传形状计算只读摘要，统一缺省值和别名，未知类型按原值比较。上游采样元数据和客户端内部分析字段不参与比较；客户端回传的工具结果元数据及其调用绑定必须保留，正文、工具参数、工具定义和输出标注不合并。增量只改写出站帧，本次完整请求仍可用于安全回退
- OpenAI 在有效输出交付前收到可安全重放的明确额度拒绝时，先隔离账号，再投影 `ClientReplayRequired`；
  丢弃未交付的原错误帧，由客户端提交完整历史开启新链，不把原增量输入交给其他账号。
  真实错误分类、状态码、发送状态和上游诊断保持不变，客户端合同见 [Responses API](api.md#3-模型数据面与模型目录)
- OpenAI 按 native → replay owner → replay any 推进，并保留官方 `previous_response_id` 语义；
  已知为 connection-local 的原生续接进入重放阶段时，在选号前返回 `ClientReplayRequired`，不认领或迁移会话绑定。
  正常 native 续接仍由连接池核对原连接及 response ID 是否可用
- 原生续接的安全容量拒绝超过服务器建议等待上限时，Core 在换号预算内发起 `RotateForClientReplay`。
  OpenAI 仅通过既有选号器迁移会话绑定并释放租约，不发送当前增量输入；客户端收到完整历史重放指令后开启新链。
  无替代账号时返回容量错误
- xAI 的续接状态只携带账号与 session ID；原生续接失效或进入重放阶段时返回 `ClientReplayRequired`，由客户端携带完整历史重发
- scope 外账号与跨 Key 复用均拒绝；发送结果不明时，仅接受 Provider 明确给出的有界传输恢复意图

账号亲和模式和保留时长由 Core 的 `AccountSelectionPolicy` 随请求冻结，设置页在通用区域编辑
`ProviderSessionAffinityState` 提供通用的偏好投影、严格等待和认领目标规则；Store 以 Provider 和不透明会话键隔离版本绑定，发送前 CAS 提交，冲突先释放租约再重读
协议身份、资格判断及原生续接约束由各 Provider 拥有，不进入共享策略

OpenAI 与 Antigravity 的内置 `round_robin` 在最高可调度权重层按账号 ID 轮换，使用按 Client Key 和 Provider 隔离的分配游标
分配游标只读，取得租约后通过共享准入接口推进；有会话认领时，游标和绑定原子提交，冲突先释放租约再重选
亲和命中、保留主绑定的临时分流、固定账号和插件显式选号不消耗轮询位置；插件委托仍参与内置轮询

Antigravity 从 GenAI 原生会话头及正文 `sessionId`／`session_id`（头优先）、Chat 显式会话头识别会话，绑定按 Client Key、模型和入站协议隔离。Chat 请求从绑定键派生 Cloud Code 的 `sessionId`
xAI 继续从自身请求身份派生模型级亲和键，共用版本绑定及 TTL；上游 session ID 与原生续接约束仍由 xAI Provider 管理
两者的优先模式在容量分流时保留合格的主绑定，绑定不再满足当前资格时迁移；严格模式等待繁忙主账号，关闭排队或资格失效时允许重选
原生固定账号请求不改写已有主绑定，诊断请求和没有亲和键的请求不访问绑定存储

OpenAI Provider 解释官方逻辑 `session_id` 与 `thread_id`，按 Client Key 隔离账号绑定
会话和轮次关系包括根线程、后代和生图借号，具体模式行为由 OpenAI Provider 解释：

- 宽松：会话内请求直接按调度策略选号，不使用主账号偏好，成功准入后更新当前账号
- 优先模式在首次成功准入时认领主账号，短时容量或单模型限制触发临时分流
  后备选择使用会话派生的稳定游标，继续受权重、评分、资格和容量约束
  账号删除、停用或凭据明确失效时，Provider 读取主账号当前事实并在后备准入时 CAS 迁移绑定
  耗尽额度的恢复窗口复用账号排队时限，重置时间未知或距离当前时刻超过该窗口时迁移，刚过 reset 的额度复核享有同长度宽限
  原生续接使用实际状态 owner，固定归属的请求只续期既有主绑定
- 严格：根线程及后代共享当前账号；绑定缺失时任意会话请求均可按调度策略首次认领，
  已有绑定的后代只跟随当前账号，账号不可用时排队，根迁移后重读共享绑定

可关联的 Search、Images、Live 创建请求共用会话绑定。严格模式下，授权池内的主账号未通过原生 Images 的模型、套餐或协议筛选时，根线程和后代均可从合格账号中借号。取得生图账号租约后，按选号时读到的主绑定原子续期；绑定已变化则重新选号。主账号具备生图资格但繁忙时，后代仍跟随主账号排队
插件显式选号由 Core 复核账号资格并取得租约，native continuation 受独立的状态 owner 与安全重放边界约束

OpenAI 固定归属请求直接读取目标账号，其余请求按冻结的账号 ID 范围查询 Store
原生会话的完整候选投影由 Provider 短时持有，按 Client Key、冻结范围、模型、原生协议资格、调度策略、传输和容量池隔离
投影从读取开始保留 200ms，最多 32 项且合计 8,192 个候选，同范围读取合并，不同范围独立
健康绑定每次重读目标账号及其冷却、运行状态和凭据，容量观测复用完整投影，最终准入由原子租约裁决
目标失效、租约争用或凭据版本冲突触发完整刷新，策略插件和受管适配器使用完整候选评估

Store 只保存带版本的绑定事实，Provider 在取得租约后、发送前原子认领、续期或按模式迁移；快照冲突释放租约并重新选择。
首次认领不依赖根线程先发请求，独立后台任务也使用自身会话绑定。
Messages 的 Claude Code 明确会话身份由 `gateway-protocol::anthropic` 解析；OpenAI Provider 在选号前按 Client Key 派生独立命名空间的亲和键，
沿用现有绑定与调度策略；原生执行在 attempt 改写后、发送前复验身份，不建立 OpenAI 轮次关联或原生续接归属。
OpenAI Provider 对无显式会话的 Responses 和 Chat Completions 入站请求，可按客户端缓存键或对话开头形成账号亲和。Messages 入站请求不按对话内容绑定账号。
亲和键按 Client Key 隔离，与会话键使用不同命名空间，不建立轮次关联或原生续接归属。
内容亲和存储不可用时，优先模式按普通调度继续选号，严格模式停止发送。
响应完成不写回账号，迁移前已准入的请求可以完成，不能把绑定改回旧账号。显式会话的绑定存储不可用时不绕过绑定发送

官方独立 Images 仅携带 `turn_id`，通过已观测 Responses 轮次关联到会话，关联同时保留根线程或后代线程的调度权限。
轮次关联保存不透明会话键，不复制账号；显式会话身份只用于校验轮次归属。
绑定和轮次关联按同一请求策略中的可配置时长保留，均按 Client Key 隔离。
受管上游适配器收到 OpenAI 协议请求时，按进入 attempt 中间件前的会话事实选号，并在成功准入后记录轮次关联。
插件改写的正文与头部原样交给适配器，不重新解释为宿主会话绑定；其他输入协议不推测 OpenAI 会话身份。
成功准入按冻结时长续期，已关联的 Images 同时续期轮次关联；更新配置不扫描旧键，响应完成不续期。
未知轮次不推测会话归属，已有轮次不能改指其他会话或更改调度权限

### 并发等待

Core 的 `concurrency` 拥有中立的有界等待位置、优先级与同级 FIFO 唤醒，不依赖账号、路由或执行会话；
账号策略仅引用其中的等待配置值。执行准入与各 Provider 选择器分别持有等待队列，按 Key/账号隔离。
运行并发仍由 Redis 原子准入与账号租约裁决，等待队列只保存当前进程中的等待位置，不复制运行计数，
也不持久化正文或在重启后重放请求。每个等待 owner 最多容纳 1,024 个等待者作为资源兜底

账号并发明细由 Redis 租约关联的最小入口事实投影，不读取请求历史。事实与租约原子创建，按 fencing 校验续期和释放；管理端只对普通池做有界分页读取

Store 监督本进程普通池与审批池的账号租约释放任务，停机时拒绝新申请、取消持有请求并停止续期，在 2 秒预算内完成已发出申请的登记及租约释放，不等待模型生成结束，也不清理其他实例的租约。异常退出或清理失败时仍由 TTL 回收

新请求不能越过同级或更高优先级的等待者，取消或完成等待通过 Drop 回收位置并立即唤醒后继
队首每 100ms 重查容量，需要复核会话绑定或跨账号容量的非队首每 500ms 重查，其余非队首等待晋升通知
OpenAI 内置调度仅在排队目标与固定归属或严格会话绑定一致时，单独重读该账号的资格、容量、目录和冷却
绑定迁移、资格变化或发现空位后恢复完整候选评估，可跨账号调度的等待者按重查周期评估整个候选池
完整容量观测和发送前准入发生在展开之后，策略插件仍使用完整候选合同，等待重查保持在同一次未发送准备阶段，不增加 attempt

Key 的 RPM 在成功准入时才计数，金额限制在入队前及成功准入后检查。
普通账号容量等待只包含并发；严格亲和下的后代线程还可等待根线程恢复或迁移绑定，但等待不使权限、额度或冷却检查失效。
密钥准入与账号选择各自从首次入队开始计时，账号重选、Provider 切换和后续重试共享账号等待预算，两层均受请求总期限约束。
账号队满或超时释放队位后，可按设置对允许换号的请求再选一次可立即准入的账号。各 Provider 仍检查原有资格、租约和会话归属；OpenAI 严格亲和在取得租约后以当前绑定版本提交迁移。
OpenAI 原生续写在本地账号排队超时后，由 Core 按换号预算排除原账号，Provider 只尝试立即准入。成功后释放租约并要求客户端以完整历史重发，原增量不跨账号发送。
队列满/超时属于本地容量拒绝，不作为上游限流反馈或 Provider 故障熔断证据

#### Guardian 独立并发

Guardian 独立额度由运行设置持久化并随调度快照冻结，每个请求沿用开始时的设置。
Core 拥有容量池、上限与等待合同，OpenAI Provider 负责识别请求类型并选择普通池或审批池。

- OpenAI Provider 在选号前通过统一协议解析识别 `guardian`；原生发送与插件上游适配器使用相同分类。
  请求头形成的协议上下文与正文 metadata 沿用编码器的既有优先顺序；其他协议不得仅凭同名字段使用审批池。
  会话亲和沿用上述选号合同，适配器不继承原生续接或 WebSocket 约束；选号后的 attempt 中间件不追溯改变已取得的租约。
- `openaiGuardianReservedConcurrency = R > 0` 时，普通池使用账号原上限，审批池使用独立上限 R。
  选号信号、负载评分、策略投影、请求容量观测和原子租约使用同一池的计数与上限，数值边界见 [运行设置 API](api.md#8-运行设置)
- Store 按账号和容量池隔离租约，复用续期、取消与释放生命周期，不复制总计数。
  管理端普通容量的观测只计普通池
- 两个池分别持有等待队列，任一池的队首不会阻塞另一池。审批等待者保持 FIFO，
  可越过单账号等待数量上限，但仍受自身队列的总等待容量、共享等待预算与截止时刻约束；取消及超时必须释放等待位置
- 配置为 0 时审批请求使用普通池；账号排队关闭时不引入隐式队列。Key 层准入仍按原有限额与排队规则执行

等待者重新选号及取得租约前复核所属池的当前队首，不凭已有 ticket 跳过等待顺序

### Client Key 限额与结算

日金额、七天金额、并发和 RPM 按 Client Key 跨账号、跨 Provider 合计，零表示不限；修改限额不重置已用金额。
Core 负责准入与结算时序，Store 持久化费用账本，Admin 负责限额配置。
密钥生效与到期时间保存在 `client_api_keys`，Core 在每次认证时对照当前时间检查快照中的有效期，无须在边界时刻重建快照。
管理员手动重置复用同一账本与 Key 行锁，在一个事务中清零所选周期金额、从重置时刻开启本期窗口并写入审计。
操作保留费用事件，不推进配置 revision。结算按完成时间判断归属，重置前完成的费用不会重新扣入已重置周期。
管理员手动对齐账号窗口时，同一事务更新所选周期的边界、从费用事件重算已用金额并记录审计。一次性对齐的窗口到期后恢复原生滚动。
插件预算回调通过 `PluginClientKeyAccess` 进入同一 `ClientKeyService` 和 `ClientKeyStore`，存储事务先复核插件实例版本，
再执行原生预算操作；不建立另一份预算状态。查询复用账本投影，不触发准入。局部更新金额上限不改用量或窗口，
仅在值变化时提交配置 revision、审计并发布；重置仍不推进配置版本。重复调用及结果未知的合同见
[SDK 预算接口](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#client-key-预算)。插件决定外部周期并提交窗口边界；
宿主以同一账本处理窗口准入、按完成时间结算和互联预算查询，不推断账号周期

- 原生日窗口按部署时区自然日划分；原生七天窗口从首次准入当天日界开始，按七个本地日历日续期，不固定为周一。
  已打开窗口不随时区切换清零或改写 UTC 边界，续接起点不得早于旧终点与人工重置边界
- 金额优先使用 Provider 上报的 USD，否则按现有模型价格估算；订阅账号的估算费用不代表上游订阅账单。
  费用归属请求完成时间，跨日请求计入完成日，延迟写入仍保留原完成时间
- 准入检查已落库金额与当前进程已接管的待结算费用，不预占未来费用。达到任一金额阈值后拒绝新请求，已准入请求仍可完成并使总额超过阈值
- SSE 持有并发名额直到终态；WebSocket 每个 `response.create` 独立准入，空闲连接不占名额。
  Core 在每次请求开始时重新鉴权并冻结当前策略，既有连接也应用已发布的限额与授权范围变更。
  换号和内部重试复用同一名额，Key 与账号并发上限同时生效；预算拒绝或启动失败释放名额

完成、失败、取消和断连使用同一结算路径，在结束时以网关请求 ID 幂等登记已取得费用。
执行会话持有费用登记与准入释放的同一个清理 future；协议等待被取消后，后续驱动或宿主 detached finalizer
继续原清理。Store 接管精确费用后立即返回，响应交付及并发释放不等待 PostgreSQL 落库；
只有执行终态、费用登记与释放均已返回，协议层才可视为 finalized 并放弃清理责任。
缺少用量或价格、无法取得 USD 费用的尝试按零累计，不创建待核账记录，也不会阻断 Key；
内部重试中已经取得的费用仍须累计。发送状态只决定重放是否安全，不能据此推断费用。
请求日志继续保留真实错误、用量与费用来源，账本按零累计不表示上游实际免费

受监督的费用 writer 按 Key 合并小批次事务，负责后台落库、退避重试及关闭时有界排空，
写入取消或结果未知时保留费用并按请求 ID 重试。
写入失败后缩小对应 Key 的批次，快速写入恢复后逐步还原批量，避免慢库反复重试无法完成的大批次。
普通准入通过同一数据库快照读取预算窗口与已落库请求，合并待结算费用并避免重复计算，不执行补账或等待结算行锁；
仅首次使用或窗口到期时开启窗口，仍与重置和结算使用相同锁序。预算准入总等待上限为一秒。
待结算费用达到 4096 笔后拒绝新准入，已准入请求的费用继续接收；缓存上限因此还包含在途请求的收尾费用。
已接管但未落库的费用仅保存在进程内存；关闭排空超时或进程异常退出时可能丢失，重启不会恢复这部分费用或建立待核账记录。
PostgreSQL 不可用或费用队列不可用时拒绝新的计费请求，Redis 继续管理并发/RPM 租约。
预算窗口与费用事件按请求准入时的 Key ID 保存，独立于凭据和请求观测日志。删除 Key 后，在途结算锁定已开启的预算窗口，沿用请求 ID 去重。
日志清理不重置金额，已有日志不会回填为账本费用。
字段与错误合同见 [Client Key API](api.md#7-client-key)

### 用量维护服务

Admin 定义明细扫描、完整分组统计、用量维护与纯计价合同，Provider 复用原生 Token 计价公式，Runtime 传递可信调用身份。插件负责报表、外部格式、来源映射、去重、调整历史、目标选择和跨调用流程

明细直接维护 `model_requests` 的终态记录，通过统计失效触发器更新投影；计价快照在维护后清空，Key 结算账本保持独立。聚合贡献使用 `request_analytics_1h` 的 `usage_contribution` 集合保存调用方输入，其他集合为请求投影。桶重建和版本重建保留贡献集合，查询在同一快照中按指定维度和归属时间合并贡献；聚合的删除由调用方管理

Store 在单次事务内完成有限批量读写和普通审计，复用观测连接与执行预算。原生统计结果遵守各自数值类型，越界返回错误，不自动修正插件数据。调用合同与时间归属见 [SDK 用量查询、维护与计价](../backend/crates/gateway-plugin/sdk/docs/usage-data.md)

完整读取在同一只读快照中持有数据库游标，Store 按需交付有界批次，预算覆盖 SQL 和消费等待。
分组统计复用互斥汇总桶与边界窄事实，路由分组使用请求时保存的分组 ID，总计独立去重。
Runtime 在父调用资源表中持有读取句柄并传播取消，SDK 保留中断等待时的在途读取。
正常完成在事务收尾后确认，提前关闭、错误和父调用结束均释放读取资源

### 模型价格与费用快照

Provider 是内置价目、服务档位、模态和工具费规则的唯一 owner；Core metering 定义中立价格覆盖与
精确金额运算。Admin 管理人工覆盖与手动同步，Host `pricing` 适配固定的 models.dev HTTPS 来源，
由组合根注入 Admin 的 `PricingSource` 端口。Host 解析来源的单价、上下文梯度与音频计价信息。
Admin 按消费方 Provider 声明的参考模型、长上下文阈值和音频计价条件生成同步预览。
Store 负责来源层、人工层与审计的事务持久化。
同步不能覆盖人工项，更新仅修改选中的模型。HTTP 合同与价格边界见 [模型定价 API](api.md#模型定价)

各 Provider 的私有 `billing` 模块按 `catalog` 与 `calculate` 分离价目和计算，模态专属逻辑按需拆分。
计价只消费显式传入的模型、用量、档位和冻结价格，不依赖 Provider 内的执行、传输或凭据服务。
账号额度查询与上游用量采集仍由原有服务负责，不能因同名 usage 或 billing 接口混入本地费用计算

编译 RuntimeSnapshot 时合并同步与人工配置，Provider 缺省项仍由其内置表解释。不可变价格集合经
Arc 随 RoutingPlan 冻结并进入所有 attempt，不在推理请求中读取数据库、Redis 或外部价目，也不复制
整份价目。Provider 按当前 attempt 实际发送的上游模型查价，响应声明的模型只作观测，费用明细复用同一口径；
自定义倍率只作用于本地计算费用，上游报告金额不变

终态观测将本地费用拆分、有效单价和倍率写入版本化快照。查询优先展示快照，缺少快照时仅在按内置规则核算的总额与记录一致时补充拆分。
Client Key 账本按同一费用幂等结算，独立于请求明细写入

## 7. 控制面与 revision

管理写入遵循统一流程：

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

账号组的展示投影与配置提交结果分离；提交后的展示查询失败不阻止已提交版本发布，响应可不附带展示记录

人工备份创建与删除不推进配置 revision，Store 在同一事务提交任务状态与审计，Worker 只接手已提交任务

运行设置的共同管理值由 Admin 定义，读取结果与替换命令显式组合这些值，各自持有版本和 Provider 画像的读写语义。
Core 只持有请求所需设置与策略约束；Store 负责 SQL 解码、密钥隔离和事务，API 负责 wire 类型与展示。
HTTP 与插件的平铺合同独立于宿主内部组合，SDK 从宿主声明生成，不手工维护第二份字段来源

额度、cooldown、目录 generation、请求统计和自动 credential refresh 属于运行时观测，不推进全局
revision；credential 轮换只推进账号自己的 `credential_revision`。Redis 通知用于缩短收敛延迟，
PostgreSQL 周期对账才是正确性基础

同一 publisher 的管理提交、订阅通知与周期对账共享编译到发布/暂停的临界区，避免旧结果覆盖新授权或
晚到的失败暂停新快照；请求读取不等待刷新锁。对账仍允许持久 revision 回退，不能只比较版本大小。
配置不可确认时暂停新请求；仅目录 generation 变化且编译失败时继续使用旧快照，留待下次对账。
同一扩展集合内，单个 Provider 目录读取失败保留上次成功的模型、能力和来源账号事实，
新账号授权仍按当前配置发布，后续目录 generation 变化或刷新成功后更新模型事实。
成功返回空目录表示模型撤回，移除 Provider 或切换扩展集合时不复用旧归属

### 后台账号导入

Admin 拥有进程内导入任务、管理员归属、条目状态与有界队列，以 `account_import` Daemon 贡献给 Host。
API 只校验任务信封、生成完整输入摘要并投影安全结果，不解释 Provider 文档；每个执行条目复用已有
OpenAI / xAI 导入用例。并发槽位由单个 Worker 统一管理，条目状态是进度统计的唯一来源。
停止只跳过待执行输入；Host 关闭时停止接收新任务并在关闭预算内等待已开始条目完成。
完成或跳过即释放原始输入，终态记录有时限和数量上限，不写 PostgreSQL 或 Redis。
前端通过当前管理员的任务列表恢复视图，轮询与任务执行互不拥有生命周期。接口、限额与重启语义见
[后台导入任务](api.md#后台导入任务)

### 登录与查询身份

管理员和密钥登录共用 `/api/auth/*`、AuthService、Redis 会话结构和 `cpr_session` Cookie。
登录类型只选择凭据校验方式，权限来自服务端保存的身份。管理入口只接受管理员身份或部署级管理 API Key；
AuthService 每次恢复 Key 会话时重新检查 Key 是否存在、启用且处于有效期内；Key 会话不能访问管理员页面和管理接口。
前端只维护一份 Auth Store，不在每个 API 请求上标记身份；401 会话失效、403 权限不足和 503 依赖故障分别处理。
成功登录替换当前浏览器的旧会话，登出必须确认服务端撤销。
管理员访问凭据和续期凭据绑定同一逻辑会话，AuthService 负责签发、身份校验、轮换、不活动期限和最长有效期。
Store 保存凭据摘要与上一代重试所需的派生盐，原子比较后替换记录或撤销；Redis TTL 对齐续期期限，
访问到期不删除逻辑会话，刷新不能重建已退出或过期的键。短窗口重试返回同一代凭据，避免响应丢失与并发刷新互相撤销。
API 把管理员签发结果投影为访问与续期两种 HttpOnly Cookie；Key 会话仅使用访问 Cookie，保持固定期限。
前端首次进入受保护页面先读取状态，未认证时尝试续期；点击、滚动、聚焦等页面活动不单独触发续期；
认证 Cookie 写入在支持 Web Locks 的环境中跨标签页串行，其他环境在当前页面串行。
请求层仅在业务接口返回 `40101` 时共用一次会话续期，失败请求及恢复期间的新请求等待同一结果；
成功后原请求最多重放一次，取消或身份已切换的请求不重放，确认失效才退出。恢复接口跳过该协调以避免循环等待。
读取请求和明确幂等的续期请求遇到临时网络或服务故障时有限重试，写操作不默认执行此类重试。
首次恢复由路由守卫等待校验后放行；临时故障阻止导航，恢复联网或重新聚焦时再次校验，不增加恢复页面。
已有页面遇到临时故障不清除身份
管理员会话保存由已加盐密码哈希派生的指纹，每次恢复时与 PostgreSQL 当前密码核对；普通设置变更不影响该绑定。
改密在 AuthService 验证当前密码和新密码策略，Store 以旧哈希条件更新密码并在同一 PostgreSQL 事务记录审计。
事务提交后旧管理员会话的指纹失配，不依赖 Redis 批量删除完成撤销；原始密码及密码哈希不进入 Redis。
KeyUsageService 从 AuthService 的服务端身份或 Core 的入口认证结果确定唯一查询范围，复用 ClientKeyStore 的额度账本投影和
ObservabilityStore 的范围查询；数据面额度查询不执行推理准入或开启窗口，入口认证和适用的请求中间件仍会执行。
API 只输出各入口所需的字段白名单，不复用管理员的宽响应。
客户端配置通过 ClientKeyStore 显式读取当前会话绑定 Key 的明文，不进入用量响应。
前端 `/key-usage` 独立于管理布局，不挂载管理员菜单或请求管理接口；各平台的配置模板、配置弹窗及 CC Switch
导入链接生成逻辑与管理端共用，明文仅在打开弹窗时获取，关闭后清除，不持久化到浏览器

## 8. 状态所有权

状态的语义所有者与存储位置分别说明。已接管、已持久化和可重新查询具有不同保证，存储产品本身不决定恢复行为

| 状态 | 语义与执行所有者 | 存放位置 | 失效或退出后的处理 |
| --- | --- | --- | --- |
| 账号、credential、分组、Client Key、设置、审计与备份任务 | Admin 编排，Provider 解释凭据，Store 原子提交 | PostgreSQL | 已提交事实用于恢复配置；发布快照由这些事实构建 |
| 已接管但未落库的 Client Key 费用 | Core 提交结算，Store writer 持有待写队列 | Store 进程内存 | 运行期保留并重试，关闭时有界排空；未落库费用可能随进程退出丢失 |
| Client Key 金额窗口与已落库费用事件 | Core 定义预算与时序，Store 执行事务 | PostgreSQL | 按请求 ID 幂等登记，日历／显式窗口共用账本；窗口版本及最近操作参数原子提交，独立于请求观测与日志保留策略 |
| 请求、进度与运维观测 | Core 或相应操作所有者产生事实，Store 异步写入 | 有界内存队列与 PostgreSQL | 排队、写入或关闭失败可能丢失；已确定的客户端结果不随记录失败改变 |
| CPR 互联共享权限与上游观测 | Admin | PostgreSQL 的 Key 与账号额度记录 | 刷新排程属于运行期；原始观测时间与本地查询时间分别解释 |
| 插件包体、安装来源、制品接受事实、实例配置与私有状态 | Admin / Store | PostgreSQL | 信任绑定已接受摘要；Runtime 按持久化事实准备发布集合，不自动重放未提交迁移 |
| admission、lease、cooldown、circuit、亲和、continuation、失败轮次、OAuth pending、目录 cache | Core 或对应 Provider / Admin 定义各自合同，Store 执行原子操作 | Redis | 按所属合同续期、过期、重查或拒绝；状态丢失不统一解释为可无条件重建 |
| 账号近期请求量 | Core 统计与快照周期，Store 保存，Host 监督 | 进程内存与 Redis 短期快照 | 重启只恢复仍在统计窗口内的计数；未保存或快照不可用时重新积累 |
| 控制面登录会话与登录限流桶 | Admin AuthService | Redis | 保存身份、绑定 ID、有效期和计数，不保存原始凭据；无法恢复有效会话时不据客户端 Cookie 重建身份 |
| 日志、OAuth 恢复记录、在线更新状态、备份暂存 | Host 或所属任务所有者 | `.runtime/` | 本地文件各自按写入与清理合同维护，不替代业务数据库 |
| 重置卡库存与消费结果 | 对应 Provider 的上游 | 上游服务 | 本地计划不能证明卡片仍可用，消费前重新核对 |
| 重置卡自动使用配置、发现时间与未决幂等键 | Admin 编排，Store 持久化 | PostgreSQL 账号记录 | 账号删除时清理，重启沿用已保存时间及幂等键 |
| Provider 公开模型与官方发布资料 | Provider | 账号目录表或运行时缓存 | 由官方来源刷新，与用户身份选择分开；过期目录的资格边界见[模型目录](#账号模型目录) |
| Windows 安装包临时直链 | Host | 进程内短缓存 | 按需解析、严格校验并在到期前丢弃，不持久化或代理包字节 |

资源寿命由实际持有者管理：Core 持有逻辑请求与 attempt，API 持有下游连接，Provider/transport 持有上游连接，Runtime 持有 RPC 调用资源。
Host 监督进程和后台任务，各所有者负责传播取消及收尾；连接重建不等于恢复原生续接状态。进程关闭策略见[启动与关闭](#启动与关闭)

账号对外状态不是独立列，而是 PostgreSQL credential/quota 事实与 Redis cooldown 的统一投影：
`normal`、`quota_paused`、`quota_exhausted`、`rate_limited`、`disabled`、`error`。账号状态按当前有效的事实计算。有限期的额度耗尽到期后释放调度限制，上游额度仍展示最近一次观测

错误保护与上游限流分别保存恢复事实并聚合冷却投影，探测恢复由 Admin 负责，详见[Worker 与账号冻结](#worker-与账号冻结)

账号目录仅将实际模型限流汇总为 `rate_limited`，详情单独携带模型和期限；整账号冷却事实不混入模型冷却。
Redis 分别保存选号冷却与模型限流的期限，原子维护限流到期索引，目录查询按当前凭据版本过滤；列表筛选、统计和详情使用相同的版本与到期规则

PostgreSQL schema 由迁移目录按编号管理；冻结、升级与校验规则统一维护在[迁移文档](../backend/migrations/README.md)

<a id="9-credential额度与主动重置"></a>

## 9. 账号与上游状态

### 账号模型目录

OpenAI 在 PostgreSQL 保存账号最近一次成功的模型目录、凭据版本、观测时间及 ETag。启动时批量恢复，按不同正文解析一次，保留每个账号的独立归属。没有历史目录也能发布路由快照；能力读取与推理不等待上游查询。
账号缺少目录或收到新 ETag 时，后台重新查询该账号。正常响应的 ETag 与该账号当前凭据和套餐的目录一致时，在内存中续期。WebSocket 握手的 ETag 由该连接首次生成请求确认一次，预热时保留。距上次成功拉取或确认满 1 小时后，由后台复查。重启后从持久化的目录观测时间起算。
账号上游查询失败后按凭据版本和套餐独立退避，从 1 分钟倍增至最多 1 小时，到期由目录任务重试。手动刷新可立即查询，成功发布后解除该账号的退避。刷新期间继续使用上次成功的目录，凭据或套餐变化后重新发现模型。
常规目录拉取共用 15 秒的凭据加载与上游查询预算。退避到期重试和手动刷新时，凭据加载仍限 15 秒，每页最多等待响应头 30 秒，读取正文后每收到新字节重新计时，连续 30 秒没有正文进展才超时。
刷新并发与节奏由 [Provider 目录实现](../backend/crates/providers/openai/src/credential/catalog/mod.rs)统一维护

OpenAI 从账号目录生成原生列表；先按冻结政策选择来源，再读取本地账号状态核对凭据版本。同一份正文可以复用，但不会把一个账号的模型授予同套餐的其他账号。客户端版本和 Key 身份不触发额外发现

### 凭据、额度与主动重置

credential 与 quota 是两组独立事实：credential refresh 不等于 quota refresh，额度接口的 401/403
也不能单独证明 refresh token 永久失效

OpenAI、xAI、Antigravity 的 OAuth 认证及账号后台操作由各 Provider 通过自身 profile 解析器读取当前全局身份，
冻结到对应上游请求，不读取 Key 覆盖；模型请求由请求上下文按 Key 覆盖优先、其次全局解析身份

- OpenAI 支持 OAuth、AT/RT、PAT 和上游 API Key。OAuth 身份来自官方 JWT claims，PAT 经官方身份接口验证，
  不信任导入文档顶层身份字段。RT-only 导入先换取 AT；AT-only、PAT 与 API Key 不参加 OAuth 自动续期。
  输入形态和适用操作见 [账号能力与导入](api.md#账号能力导入与-oauth)
- OAuth 自动续期按运行时设置的提前量触发，默认 300 秒对齐官方客户端 exp 前 5 分钟的刷新窗口。
  每个账号的有效提前量在 [margin, 2×margin] 内由账号 ID 派生稳定错峰偏移，减少同一时刻
  到期账号的集中刷新；恢复窗口内的强制刷新不受偏移影响
- OpenAI 手工与后台续期在取得账号刷新租约后复核凭据版本，租约覆盖 RT exchange 与提交。
  响应 Cookie 捕获及风控清理共用该租约，避免推进版本导致已换回的 token 无法提交。
  模型 401 只按版本写回到期时间或账号状态；若并发写回推进版本，仅对仍在使用的同一 AT 重新处理。
  同一 AT 的成功响应可清除更早版本的 401 记录并中断连续风控失败；核对期间新到的失败仍然有效
- xAI 支持 OAuth session 和 Responses API Key；API Key 不执行 OAuth 刷新、身份查询或官方额度操作。OAuth 刷新额度时同步查询官方实时订阅，
  只把套餐事实写入现有 quota JSON。明确无付费订阅的个人账号显示 Free；查询失败、缺失字段或
  团队身份不推断为 Free，订阅查询失败不影响额度观测
  普通 Token 续期与刷新退避保留提交时的账号资料及额度快照，显式凭据轮换仍按原子提交合同失效旧观测。
  xAI Provider 在缺少可展示上游额度时投影本地 24 小时滚动统计，Admin 按该窗口展示日用量，额度预测使用完整周/月窗口
- Antigravity 支持 Google OAuth 离线授权和 GenAI API Key。版本 1 账号文件可同时保存两种凭据；OAuth 导入通过 refresh token 重新验证权限与主体，不采信文件中的历史观测。API Key 只校验地址与密钥格式，模型目录按账号和凭据版本隔离，不执行 Google 身份、项目发现或额度查询。
  OAuth 每轮操作从运行策略读取全局 AGY 选择，由 `profile` 统一解析并冻结出站身份，换码、刷新和身份查询使用同一画像，不读取 Key 覆盖。
  `loadCodeAssist` 的付费套餐优先于基础套餐；分组额度和模型额度保存到同一带凭据版本的快照，独立模型耗尽不升级为整个账号耗尽。
  Provider 在额度观测中保存与同次模型目录核对的分组成员 ID。Admin 按模型和窗口边界汇总本地 Token，账号用量另按部署时区今天及前 6 天统计，展示为“近一周”。选号及互联分别读取同一份模型额度事实，失效观测保持未知。
  账号列表和展开的额度面板读取已保存的快照，点击“刷新额度”时立即查询上游。默认的定时刷新模式下，后台补齐启用账号缺失或凭据版本失效的快照。健康账号仅在距上次观测已满 5 分钟、且有生成请求在该次观测后成功完成时补查。无上游额度组时，所有已知模型均耗尽才暂停整号，首个模型可重试时解除。账号状态与选号共用这一截止时间，到期后按其余账号条件参与调度。定时刷新模式同时允许后台复查
  同一 OAuth 身份续期、重新授权或重复导入时，注册标识、套餐与上一凭据版本匹配的本地目录可续用，保留原观测时间；定时刷新模式下由目录任务补查缺失目录。新增 OAuth 账号提交后，首次额度查询同时更新模型目录。零主动探测模式下已有账号沿用可用快照，补查和耗尽后的额度复查均由管理员手动触发
  OAuth 真实请求收到明确的配额耗尽 429 时，按上游额度说明和模型目录确定归属，暂停该账号同组的所有模型。无法确认唯一归属时只冷却目标模型。组内任一窗口耗尽即暂停，所有组均耗尽才限制整号，首个组恢复后整号可重新调度。优先遵守上游重试或重置时间，缺失时退避 5 分钟
  生成、计数、目录和额度查询共用 Google 结构化错误分类。明确的账号验证要求写入 `invalid/account_unverified`，账号停用写入 `banned/account_banned`；普通权限拒绝不推断为账号封禁。后台目录和额度查询跳过这些账号，管理员完成上游验证后显式恢复账号状态。普通令牌续期保留提交时的访问状态，不能解除在途请求确认的拒绝
- 账号导入和 OAuth complete（包括重新授权）在凭据提交、Provider 缓存失效与运行快照发布后，
  由 Provider 选择本次需要查询额度的账号，Admin 在后台分派查询。管理请求在观测完成前即可返回，查询失败记录告警。
  同身份重新授权在事务内保留额度观测和按桶预热进度，旧凭据版本的在途观测无法覆盖新版本。
  手工和后台 credential refresh 仍不隐式刷新 quota
- quota refresh、正常推理返回的 rate-limit headers 和后台健康任务汇入同一额度事实；Provider 使用套餐
  事实进行展示、目录 cache 隔离和请求资格检查，不创建套餐专属状态机。
  OpenAI Provider 将其中明确的套餐变更与额度原子提交，共用凭据版本和观察时间保护；
  空值及 `unknown` 不覆盖套餐，同族泛化值保留具体子类型。Token 刷新保留提交时的账号资料

OpenAI 响应头的额度窗口按头名前缀归属，普通 Responses 的 `x-codex-primary-*` 和
`x-codex-secondary-*` 更新账号通用额度。
仅在图片生成和编辑端点，若 `x-codex-active-limit` 指向具名计量项且没有该项的独立额度头，
通用窗口才归入该计量项。Provider 按计量项独立保存，具名额度不改变账号级套餐访问结论

额度桶设置属于管理员策略，按通用窗口保存上限与可选预热模型。OpenAI Provider 只将通用桶的实际使用率用于上限判断，
与有时效的 Smart 排序信号和上游额度耗尽事实分开。选号、等待后重选和管理端投影共用窗口身份及比较规则；
响应头和流内额度事件在采集时固定观测时间，流结束与写入重试不推进该时间；合并时逐条排除不晚于已保存快照的事实，避免在途旧请求覆盖刷新后的额度。
合并写入前核对所读快照的版本，版本冲突时按原观测时间重新筛选和合并。部分观测缺少已触发窗口时保留该窗口的最后证据。已暂停账号切换出口时保留原生额度快照和观测时间，后台额度任务继续复核

按桶预热由 OpenAI Provider 解释重置时间、五分钟延迟和本轮使用证据，与 Cron 共用已有预热 worker 和单账号发送逻辑。
请求使用时间按额度来源保留在 Provider 额度正文，未产生实际输出的失败响应只更新额度事实；刷新 `/usage` 保留本地使用证据。
Store 在账号行独立保存不透明预热进度，通过凭据版本、配置、额度快照版本及账号状态原子领取，不推进配置版本。
用卡确认后，OpenAI Provider 将最近一次消费的请求 ID 和可用的卡片 ID 随周桶预热进度一起保存，用于识别本次消费的重试。
已领取的请求不因超时、取消或重启重放；普通凭据续期保留进度，身份替换或额度事实失效时同步失效进度

OpenAI Provider 统一解释点数可用性，主动查询、耗尽恢复与失败回读复用同一规则。
Store 在账号事务内保存点数放行依据与快照；关闭自动使用时撤销该依据，迟到观测不能绕过开关。
放行条件与默认值见[账号额度 API](api.md#查询与账号字段)。
无可用点数的失败回读保留已确认的拒绝；常规刷新在到期前仍按窗口证据恢复，本次耗尽之后的
已确认窗口 reset 全部到期后可依据新的明确放行观察恢复。拒绝给出的窗口时长随该次耗尽事实持久化，
OpenAI Provider 将其与通用窗口匹配。无法确认耗尽窗口时，保留拒绝给出的复查时间和
此前已知的通用窗口。查询沿用 credential revision 与观察时间隔离，不允许旧查询撤销较新的失败；恢复条件和后台复核节奏见 [账号额度与状态](api.md#openai-身份额度与状态)

OpenAI 订阅周期属于按需个人信息，不是额度事实。Admin 账号用例通过现有 Provider 管理端口并发读取
个人资料统计与订阅，汇聚为一次只读响应；Provider 继续拥有各自的认证、出站代理与上游协议处理。
订阅不由 quota、导入或后台任务触发，不持久化。汇聚结果返回前核对账号身份与 credential revision，
避免重新授权期间展示混合身份信息；单项失败不丢弃另一项可用结果。前端只在打开「个人信息」或手动
刷新信息时请求，关闭后取消等待，不维护两套请求状态

主动额度重置是 OpenAI Provider 的不可逆上游操作：列表查询和消费都直接使用当前 Desktop 请求画像；
完整卡片库存不落库。消费请求携带调用方生成的 UUIDv4 幂等键，同一账号的手动与自动消费共用进程内锁；
发送结果不明确时必须复用原键。确认成功后显式回读上游 quota，不能直接改本地重置时间

Admin 仅为开启自动使用的账号保存卡片 ID、到期时间、下一次发现时间和未决消费。每日发现按账号独立随机，
已知到期计划在提前窗口前段错峰；Worker 租约限制为单个执行者，每轮最多处理 100 个到期账号，并发复用
凭据刷新配置。临期模式只调度到期计划。周额度模式在有卡或等待额度恢复时错峰检查本地快照；
有卡且额度达线才复核上游。消费后的新观测确认额度恢复后解除重复用卡保护，若已无卡则只保留每日发现。
消费前重新核对上游卡片；外部已消费的卡片移出计划，已消费响应为终态。
消费幂等键先持久化再发送，结果未确认时退避重试，到期后停止；确认结果先落库再刷新额度。
设置剩余周额度上限时，Admin 在新消费前通过 Provider 刷新额度，复用账号周窗口归属；超过上限或无法确认时保留卡片重查。
上游明确返回 `nothing_to_reset` 时清除未决键并保留卡片，下一次消费使用新键；未确认操作始终沿原键完成确认。
计划写入通过版本比较拒绝过期覆盖，全局使用时机、提前时间或周额度上限变更唤醒本地重算，关闭自动使用保留未决键供重新开启后恢复

### 账号出站代理

出站代理属于账号配置，由各 Provider 在推理、OAuth 服务端交换/刷新、额度、目录和资料等请求中统一使用。
显式指定的代理优先，连接失败即报错。未绑定或账号所绑代理被禁用时使用部署默认出口：按目的协议匹配网关进程的 `HTTP_PROXY` / `HTTPS_PROXY`，其次使用 `ALL_PROXY`；命中 `NO_PROXY` 或没有适用代理时直连。WebSocket 按对应的 HTTP 协议匹配；TLS 仍验证证书。
用户浏览器访问第三方授权页时的出口不受网关设置控制

连接池按出口隔离。修改或启停代理推进配置 revision，使后续请求使用新出口；已执行请求可沿原连接完成。
代理变更不推进 `credential_revision`，不会使进行中的令牌刷新因凭据版本冲突而丢失结果。
xAI 的推理连接池继续按账号绑定隔离；OAuth、目录/计费辅助请求在各自 transport 内复用有界出口
client，OIDC 的 JWKS 缓存与单飞归属对应出口状态。凭据变更后由目录任务按账号当前出口重新发现；JWKS 过期或获取失败仍不使用 stale fallback

代理独立保存和测试，通过 `outboundProxyId` 绑定账号；账号保留解析后的 URL 供 Provider 使用。
出口测试结果属于诊断信息，不作为选择、授权或导入绑定的准入条件。
双栈出口并发检测，延迟对应首选可用出口的 HTTP 探测耗时（IPv4 优先），不包含另一地址族失败的等待；
检测仍等待两个地址族完成或超时，以保留双栈可用性结果。两者均失败时，延迟为整体检测耗时。
管理员配置的站点测试目标由代理管理模块持有。站点探测复用出口和并发额度，结果仅用于当次诊断；持久化出口和位置仍由双栈探测更新。
代理启停由代理记录独立持有；关闭时保留绑定、连接配置和位置规则，账号执行使用部署默认出口，
不使用该代理的位置覆盖，重新启用后恢复原出口。
连接配置改变时在同一事务内同步关联账号并清除旧测试结果。
删除代理在同一事务中校验版本、解除全部账号绑定并写入审计与配置 revision，账号其余事实及凭据版本保持不变。
关联账号支持单独移除：在原子更新中校验当前代理 ID，只清除账号的代理 ID 和 URL，
保留账号其他设置；提交配置版本与审计后复用快照发布流程，使后续请求使用部署默认出口。
代理目录只携带关联数量；账号明细通过独立分页读端口按需查询，
在同一个只读快照中统计并读取有界页面，不在目录中聚合完整账号数组。
文件及 AT/RT 导入在上游凭据交换前取得 PostgreSQL 会话级共享咨询锁，直到凭据提交后释放。
代理修改、删除和测试结果写入通过同一资源的事务级独占锁检查，导入期间直接返回冲突。
导入保护连接数量有界，不占用提交所需的连接池槽位，也不持有空闲事务。
请求取消或进程退出时关闭会话并释放锁。探测器由组合根注入 OpenAI 的 HTTP 客户端构建函数，
复用其自定义 CA 加载与证书校验规则，Host 不依赖具体 Provider 包

导入器在认证交换前解析并校验账号出口。sub2api 的代理引用按完整 URL 登记为共享代理并绑定账号；
其 SOCKS5 配置按远端 DNS 语义转换为 SOCKS5H。账号导入只迁移账号及出口，不迁移下游 Key、余额或历史用量。
代理认证信息仅通过敏感账号导出返回，列表、详情、Debug 和普通审计不得暴露；数据库及备份按凭据保护。
输入字段、协议支持与导入校验见 [账号 API](api.md#5-账号)

### CPR 互联观测

推理转发路径随请求作用域继承。部署标记持久化于 PostgreSQL，同库副本共用，启动后从内存读取。
Admin 从当前连接的观测发布互联身份，Provider 经已有只读端口获取，只向已识别节点发送路径，向普通模型上游剥离。
身份判断不依赖额度新鲜度，连接变更立即使旧身份失效；WebSocket 连接池按路径隔离，入口发现本部署已出现时拒绝本次转发。

共享端由 Admin 汇聚已授权分组中的本地账号事实、Provider 只读额度和当前 Key 费用账本，API 负责版本化线协议输出。
导出同时核对请求冻结权限和当前共享设置、分组及认证方式，不回源查询，不输出账号凭据或本地账号标识。
协议按版本和能力识别，第三方实现与内置节点使用相同合同；数据块按授权独立提供，预算周期由上游账本决定。
Admin 集中校验与裁剪公开能力，展示和调度消费同一份观测；缺失预算或窗口保持未知，共享端不转发接入端的远端快照。
Admin 为账号聚合设置独立并发上限，满额立即返回可重试的限流响应；模型展开按响应字节预算提前拒绝必然超限的组合，批量投影定期让出执行时间，避免重查询占满共享数据库与执行资源

Admin 的 `peer_link` 分别拥有共享导出与上游消费用例；上游消费统一处理发现、协议校验、同步、展示和调度投影。
Provider 声明可互联的认证类型并提取连接信息。OpenAI 支持从 API Key 账号接入，xAI 原生账号可参与共享导出。
Host 执行有界 HTTP 请求，复用组合根注入的证书策略和账号出口；Store 通过通用账号额度端口保存不透明观测，不解释互联或 Provider 协议。
互联与原生额度共用 `provider_quota_json`、`quota_observed_at`、凭据版本和额度访问事实，每个账号仅保存当前来源的观测。
Admin 将明确不支持互联的结果绑定连接身份保存于同一观测，不伪造额度快照或改变额度访问状态。
明确不支持协议或关闭共享时清除互联身份，普通鉴权失败保留原身份，两者均清除共享数据。列表与详情从同一观测投影识别结果，调度只消费实际快照。首次探测失败不建立互联身份。
OAuth 额度解析属于 Provider，CPR 发现、解析与投影属于 Admin；账号用例按能力分派读写与刷新，不将两种协议合并为同一解析服务。
凭据新建、导入或授权提交后，后台首查复用同一额度分派，不等待周期同步或阻塞保存请求。
互联首查、手动刷新和周期刷新共用服务级并发上限，排队后读取当前凭据；失败或取消释放名额。
互联周期刷新沿用运行期排程和 Host Worker 租约，分批轮转账号，同一账号的并发刷新通过运行期锁合并。
已确认不支持的当前连接停止周期探测，重启沿用识别结果；无识别记录的账号由后台补查，暂时失败仍退避重试。
连接身份变化后重新识别，手动刷新可在最小间隔后重新探测。
已识别连接按本地快照年龄和观测后的成功生成记录补查，耗尽账号按重置时间或兜底间隔独立复核。
使用记录由 Store 批量查询，互联身份、授权退避和快照有效期由 Admin 解释。
额度时间戳支持轻量缓存校验，普通账号和凭据查询不加载额度正文，完整观测分批读取

共享端按 Core 的预算规则从本地账本生成明确的访问状态，与本地准入共用口径；金额字段只供接入端展示。
共享端默认公开访问状态，无需公开账号池额度。接入端 Admin 统一解释该状态，供展示、调度和同步使用，未知或过期时保留已有状态。
通用额度写入按凭据版本和查询开始时间提交快照，并独立保护访问事实的观察时间；网络查询可附带连接校验，在同一事务核对出口与启用状态。
互联账号重新授权或出口变更使旧快照及互联识别记录失效，正常 token 续期保留额度；授权撤销提交不含共享内容的观测和时间屏障，阻止更早响应重新发布旧内容。
互联解析只提交有效且明确的预算访问事实，额度同步不改变凭据或独立冷却

Admin 按连接身份及额度观察时间缓存管理摘要与调度投影，解析和投影在锁外完成。
Core 定义互联身份、调度信号的只读端口，组合根绑定观测来源；Provider 不持有控制面服务，弱引用避免互相保活。
互联密钥的并发上限随有效观测参与普通账号选号和租约准入，账号手动配置优先。分组与概览按额度观测版本核对容量，账号配置与观测各自保存。
账号和凭据提交后的共用通知更新原生 Provider 与互联派生状态，插件账号写入复用同一流程；
互联按当前连接身份失效观测，普通信息编辑保留已有摘要与刷新退避，停用或删除时释放运行态。
账号列表、概览与代理关联账号核对观测版本后复用预算与池摘要，详情读取逐节点窗口；手动刷新通过共用账号额度接口等待查询完成并返回结果。
界面复用现有额度窗口，保留上游原始观测时间；Key 金额、原生账号百分比和本机 Token 用量分别解释。
请求与字段合同见 [CPR 互联 API](api.md#cpr-互联只读协议)

<a id="10-观测与后台任务"></a>

## 10. 观测、错误与后台任务

管理观测查询与统计 Worker 共用 PostgreSQL 连接预算，为请求执行保留连接容量。每项操作使用一个受预算约束的连接，排队计入总操作预算；
Store 声明配置后的读取时限，缓存沿用该值，统计事务只在事务内设置 SQL 时限，归还连接时不污染其他查询；
超时或调用方取消后，名额持续覆盖 SQLx 的协议收尾、事务回滚和连接归还，不能随查询 Future 提前释放。
请求列表的精确总数与候选页共用数据库快照，深页先按时间分段定位，再按距区间首尾的较短方向读取，
返回顺序和页码语义保持一致。

Store 从请求源事实维护窄事实及十五分钟、小时统计状态，账号用量与分组费用复用同一套已交付用量指标。
完整时间桶在数据库内合并，边界与不能由汇总表达的筛选在数据库内精确聚合；向应用返回的状态按输出分组组织。
计数、金额与分布状态的旧贡献撤销、新贡献合并和事实替换共用事务，构建期间只调整已扫描前缀，
不可相减的极值按受影响分组重算。同步账号用量查询在同一快照补齐待投影源版本，读取结果包含尚未完成异步投影的用量。
空统计分组删除和极值重算在事务内按集合分批执行，避免历史清理产生逐组 SQL 往返。
请求队列为仍存在的源请求预留部分批量，其余名额按最早入队消费，清理积压期间持续发布新请求统计，同时推进旧贡献撤销。
统计 Worker 跨周期保留消费批量上限，整轮无进展超时或存储操作超时后缩小批量，满批快速完成时恢复吞吐；
维护锁竞争造成的空轮不重置批量，未提交事务与未确认队列项由后续周期重试。

用量洞察的请求并发由 Store 在同一读取快照中按请求开始、完成时间聚合，运行中请求计至查询范围末尾。
Admin 按卡片与所选指标向 Store 请求计数、金额或分布，缓存按范围、筛选和指标隔离结果。
性能卡片只有负载选项读取请求并发；Key 用量与 Dashboard 趋势不请求并发计算，完整洞察的缓存仍按并发选择隔离。
每个时间桶返回按持续时间加权的平均并发和峰值，Admin 按各桶的有效时长合并全区间平均值，并取全区间峰值。
该趋势使用请求记录，不读取 Redis 准入租约，也不参与容量裁决；筛选与统计口径见[用量统计](api.md#记录范围与统计口径)

### 额度预测

账号容量预测属于 Admin 的只读派生规则，不参与 quota 权威状态、调度或金额结算。Store 通过专用采样端口
在同一读事务快照内返回截至观测时间的累计数值及有界历史 Provider 文档；对应 Provider 复用协议解析器解释
文档，不在历史查询中刷新上游额度。观测通过 Core 的
请求结算持久化，账号关联由实际执行上下文确定，窗口身份与归属必须匹配当前额度窗口。Admin 按中立的额度
事实选择近期进度段预测剩余量，再加本周期已记录用量形成周期总量。
周期以额度重置为边界，重置后累计与样本重新开始。该采样不改变全站完整交付用量口径，不创建第二份
持久化额度状态。部分 Token/美元费用缺失仅提示精度限制，继续按已记录数值估算；对应数值完全不可用时
才不返回该项预测，不按请求数量补齐未知消耗。历史请求完成时间只是额度时间的近似，不承诺严格扣额归因
或预测准确率。公开字段与采样门槛见 [周/月额度预测](api.md#周月额度预测)

采样规则：

- 同一额度窗口内，每累计至少 5 个百分点形成一段，使用最近 3 个完整段及尾部计算合并比值，不平均逐请求的小分母比值
- 重复读数不增加段数，大于 1 个百分点的额度回落、累计计数倒退或窗口身份变化会中断采样
- 同窗口回落保留已记录累计；触顶后恢复可用不代表新周期，不能据此重设累计基线
- 本周期累计从当前快照的窗口起点查询。OpenAI 历史读数须匹配额度桶、槽位、时长和明确套餐。重置时间的偏移本身不触发换段，已过期的读数不参与剩余量估算
- 当前窗口覆盖旧读数时，要有两次独立请求报告的到期时刻均已过去，且随后两次独立请求都显示已用比例回落超过 1 个百分点，才从新段首条读数重新累计。等待第二条读数期间保留累计并暂停估算
- 跳过缺少套餐的历史读数，确认套餐变化后从新段重新累计
- 重置后从新段重新累计，无法精确归属的用量不补算；只有账号在窗口开始前加入且无已知断点时，才允许以窗口累计量替代增量采样
- 历史点抽样不缩减区间累计用量，同一完成时间共用同一累计值

预测数值复用统计投影的十五分钟开始时间桶，并以账号与五分钟完成时间桶分组。
完整完成时间桶合并累计量，跨采样截止值的小桶、开始时间边界和重建区间读取窄事实；
同一快照撤销待投影旧版本并加入当前源版本。预测采样保留请求完成状态，不按恢复标记排除请求；其他业务统计排除恢复请求。
Provider 文档按账号和完成时间索引读取，预测每个采样槽只保留最后一份。
插件的[额度历史查询](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#基础事实)沿同一索引分页，由 Provider 解释所选窗口；
它保留重置前后的读数，不计算预测或累计消耗

### 请求记录与交付

逻辑请求观测由 Core 在初始化 `NewModelRequest` 时从当前 operation 组装，协议层统一解析通用字段。
这一阶段可能已包含 request 中间件改写，不自动等同于未经处理的客户端原文；实际出站与响应事实由所属 attempt 另行记录

| 观测来源 | 归属与合并方式 |
| --- | --- |
| 当前正文与协议上下文 | 协议层解析推理强度、预热与压缩等通用事实，不依赖首个候选 Provider |
| 端点模型与续接私有状态 | 端点模型由目标 Provider 补充；模型请求优先查询候选中持有原生会话状态的 Provider，否则按候选补充恢复关联；插件私有会话不作为原生历史配置 |
| 内部调用分类 | Core 从可信执行上下文确定，客户端同名字段不能覆盖 |
| 上游发送与响应 | Provider/transport 提供 attempt 事实，不反向覆盖成客户端原始声明 |

Provider 的补充不覆盖协议层通用解析。历史推理配置只作为协议解析的显式输入，配置更新、历史配置与顶层值的优先级，以及 Messages 的显式值口径，统一遵守 [API 记录口径](api.md#记录范围与统计口径)

重试前清理所属响应的用量、费用、计时与响应 ID，丢弃的 attempt 不得污染最终响应计量。
Client Key 账本独立累计各次 attempt 已取得的费用，不能因重试清空既有费用或未知计费状态

Provider 独占首事件、首字、首推理和首正文的观测，以及上游计时的协议解析，通过类型化响应观测交给 Core。
Core 只接收这些事实并记录请求总耗时，不从 canonical 事件补记输出计时；
未观测到的时间保持未知，各 Provider 的首字边界见 [记录范围与统计口径](api.md#记录范围与统计口径)

请求观测通过有界进程内队列异步投影到 PostgreSQL。普通额度之外预留四分之一容量给失败与请求生命周期记录，
进度更新不能消耗预留；同一请求仍按入队顺序写入。容量耗尽、Store 暂不可用或进程退出超时时，
观测记录可能丢失并累计指标，拥堵与写入失败告警按累计计数限频，不改变客户端响应。
Usage 详情中的 attempt 因此是 best-effort，并通过
`attemptsComplete: false` 明示不完整性

`model_requests` 保留身份、生命周期、业务检索、用量和费用列；请求与账号快照、路由展示信息、
计时、调度、传输、响应和恢复耗时存入受类型与完整性约束的 `request_observation_json`，不另存同义列。
Store 按生命周期原子更新所属分组，保留其他阶段的事实；查询通过 `model_request_observations`
集中提取类型化字段，Admin 与 API 不依赖数据库 JSON 路径。官方计时与本地计时分别归入
`timings.upstream` 和 `timings.local`，缺失保持未知；原始错误、Provider metadata、费用快照及
诊断轨迹仍按各自合同独立保存

`model_requests.deadline_at` 是异常回收租约的到期时间，运行会话持续刷新，且不超过显式执行截止。
进程退出后停止刷新，Worker 按过期租约收敛遗留的 running 记录；该观测续期失败不取消客户端执行

模型执行以 `model_requests.id` 标识，上游身份由 `upstream_request_id` 保存。
API 输出模型执行与上游请求的关联信息，具体响应头规则见 [数据面接口](api.md#3-模型数据面与模型目录)。
入口 middleware 的 ID 用于入口日志，不作为模型请求的主键或检索映射。
失败终态及中间失败的上游请求 ID 优先取对应 `ProviderError`，缺失时再取该 attempt 的响应
observation、调用 metadata；最终失败的关联头不与 opening 身份混合

Responses HTTP 的 `request_trace` 按入口 ID 记录正文接收、认证、解压、解码和执行准备阶段。
`http.body.received` 的 `receive_ms` 从入口 middleware 开始，覆盖正文读取及 extractor 开销；
`encoded_bytes` 是解压前实际收到的正文字节数，`http.body.decompressed` 的 `decoded_bytes` 是解压后大小。
这些计时不属于模型执行耗时，也不能单独解释为客户端纯网络上传时间

正常路径的请求行仍在首次合法 ProviderStream 建立后随 attempt 合并创建。已进入 Core 执行会话、
但在首次合法冷流建立前发生的无可用账号、准备失败、超时或取消，复用同一请求表补写失败终态与
诊断快照；没有实际 attempt 时计数为零，账号与传输保持空值。Provider 的准备过程不得发送本次请求的
上游握手或业务载荷，也不得启动独立发送任务；已合法登记冷流后，即使没有首事件也保留真实 attempt。
这一冷流约束同样覆盖 attempt 中间件的响应读取，Core 校验元数据并登记 attempt 后才允许开始读取。
不能因首写失败或缺少 metadata 而伪造零尝试、账号、传输或 `not_sent`

Provider 流返回错误时，Core 会话保留原始错误、随附事件与重试决策，取消单次等待后可继续处理同一次失败

终态观测写入由会话持有；事件等待被取消后，后续 poll 或 detached finalizer 继续同一个 future，
保留原结果及完成时间，不重复创建请求。观测写入失败仍为 best-effort，不阻断费用结算与准入释放。
执行会话前的拒绝不创建模型请求：API 通过统一 HTTP 入口记录鉴权、解码与中间件提前失败的运维事件，
Core 负责路由、权限、取消、期限与准入拒绝。是否进入 Core 观测由内部交付标记传递，不能用预分配 ID
或响应头推断，也不在两个 owner 重复记录同一拒绝。入口 ID 关联 HTTP 运维事件，不冒充模型请求 ID。
异步投影仍可能延迟或丢弃，不能将“无记录”解释成没有发生错误

只有完整交付客户端的成功推理响应进入 Token、延迟和成本聚合。Responses 协议解析根据请求的
`generate: false` 将连接与上下文准备归类为 `prewarm`，不信任客户端单独声明的同名 metadata。
Store 的共享用量口径排除 OpenAI 原生预热和零次上游尝试的本地预热，账号用量与额度预测复用同一规则；原始请求审计、响应额度
观测和费用事实仍保留，不将未知费用改写为零，也不影响 Client Key 结算账本。
OpenAI Responses 的统计档位与本地费用估算统一使用 Provider 最终发给上游的请求 `service_tier`，
不由响应回显覆盖；未发送档位时保留缺失值，展示与估算按标准档处理。上游响应档位独立保留在
Provider metadata 的 `upstreamServiceTier`，不改写客户端收到的响应，也不据此断言实际加速效果

### 错误与诊断三层边界

错误信息按用途分成三层，不能用同一个 `message` 同时承担协议、界面和诊断职责：

1. **数据面协议错误**：`/v1/*` 遵守调用入口的 wire 合同，Messages 使用 Anthropic 错误封套与 SSE error 事件。
   可交付原始上游响应时保留其状态、headers、content type 和 body；原生续写额度恢复由 Provider 单独投影客户端响应，
   真实上游事实仍用于诊断和记账。
   本地 fallback 使用数据面稳定机器码与安全英文，不受管理端中文化影响
2. **控制面展示错误**：`/api/admin/*` 由 API 统一 HTTP 状态与数值业务码，由 Admin/API owner 提供安全中文
   文案。extractor rejection、namespace 404 和 method 405 也使用同一 JSON 信封；任意 Store、Serde、
   Provider `Display` 不得直接跨越 HTTP 边界
3. **受控错误详情**：运维错误详情分别保存本地原因链与上游响应，原始字段不翻译、不补造，
   不进入普通 Admin 错误信封、Debug、普通日志或持久化错误摘要。连接测试只展示该接口允许的诊断投影

错误分类负责公共响应、重试和账号处置，原始上游 code 独立保存，不受已知分类白名单限制。
本地请求校验的安全消息、机器码与字段路径由校验方显式提供，Provider 和 Core 保留这些事实供 API 交付，不从错误来源或字段值推导。
本地异常通过标准 `Error::source` 跨层传播；Core 的不透明来源载体保持底层类型，不依赖数据库或 HTTP 库，
普通格式化不展开来源。Store 统一基础设施不可用的转换，Provider 拥有业务分类，
插件 Runtime 集中投影 RPC、fault 与上游适配事件，调用点只附加原始来源与执行上下文

Core 的 `ErrorDetails` 统一投影受控详情，Provider、管理请求和后台操作复用该格式。
原始上游正文与本地原因链分开承载，主原因与附属清理失败合计最多保留 32 个节点、64 KiB 文本，
截断明确标记；显式回滚仍等待资源释放，回滚失败附加到主失败，不替换其分类与原因。
本地续写拒绝和 WS Close 派生分类不写入原始上游 code；关闭码与原因保存在关闭事实中。

请求 URL 等请求方向的敏感上下文在附加来源前移除并标记。错误快照保留来源与错误详情，
协议透传响应和未交付事件仍由当前请求独占。详情计入观测队列的内存预算；
队列满、关闭超时或写入失败仍可能丢失记录，沿用丢弃与写入失败指标，不自动重放不保证幂等的写入

管理请求在 API 出口按 request ID 记录一次内部失败，后台任务由 Host 监督器记录；
OAuth 刷新和准入释放等内部处理后继续运行的失败，由消费失败结果的 owner 记录。
这些操作通过 `OperationalDiagnostics` 复用现有有界观测队列与 `ops_events`，
不创建模型请求，也不把基础设施失败冒充成 Provider 上游响应。
OAuth 响应中的令牌字段和回显的刷新令牌在进入受控详情前脱敏，普通日志不展开正文。

日志由作出处置的边界记录恢复、放弃或终态；仅传播错误的层不重复打印。
传输收包使用 debug 摘要，普通日志使用稳定阶段、分类与 request/attempt 关联，不展开原始正文、
任意上游 code 或关闭原因。受控详情无法写入时不能回退到普通日志打印原文

Core 从执行错误生成一份失败诊断，展示与导出共用其中的分类；事件摘要截断时保留有界的失败诊断，
并显式标记截断。完整上游错误归运维错误记录；Admin 按故障目标与关联请求收集已存证据，
API 在认证后的下载边界统一移除凭据并生成诊断文件，Vue 只发起下载。
采集使用共享截止时间和记录上限，部分读取失败保留已有证据并报告缺口；当前环境与事发配置分别标记

Provider 管理适配在仍持有结构化失败事实时选择静态 `public_message`；Admin 将其转为可安全展示的
`AdminError.message`，API 保留其中的 502／503 具体原因，无公开消息时才使用通用回退。认证与未知
内部异常仍保持固定文案，不能把任意 Provider／Store 的 message 直接放行。
管理提示与 Worker 的处置分类是不同职责：例如 OpenAI 刷新已收到 401 时，可以提示已解析的令牌
拒绝原因，但不因此改变现有有界恢复退避和账号终态判定。刷新繁忙、已知上游失败与结果未知分别映射为
409、50201、50202；结果未知不能触发自动重放一次性凭据，Vue 也不重新解析上游错误码或正文

连接测试的 `gateway` / `provider` / `upstream` 来源以及 `not_sent` / `sent` / `ambiguous` 发送状态由 Core 在
仍持有完整执行错误时一次判定；Vue 只能根据稳定字段生成摘要，不能匹配英文错误句子反推来源

管理端的请求反馈、静默查询和批量操作提示由[前端请求层](#34-前端模块职责)持有，不在服务端重复定义界面交互

### Worker 与账号冻结

Worker 由各 Bundle 贡献、由 Host 统一监督：

- Store：过期请求恢复、PostgreSQL/Redis 观测队列和近期请求快照任务装配
- Host：历史保留任务，持有调度、单轮行数/批数/时长预算、取消和日志；Admin 校验[保留窗口](api.md#历史保留)，Store 执行有界批量删除
- Core：`runtime` owner 的 RuntimeSnapshot 周期对账和 Redis change 订阅
- Admin：S3/R2 备份 daemon，负责调度、执行、删除收敛与保留清理；
  以及账号错误保护恢复 worker（到期解除或探测恢复）、重置卡自动使用和公共 CPR 互联同步
- Provider：credential refresh、quota/catalog 健康、账号预热和官方版本/etag 检查

OpenAI 客户端画像由 Provider 每小时检查发布元数据，发布标识变化后才提取对应制品版本并发布画像。
同版本的有效制品缓存每 24 小时续期，保留 30 天；续期保留原核验时间，失败不推进成功写入游标。
版本及缓存更新失败保留当前画像，下轮继续尝试；Host 只监督调度与取消。

Antigravity 启动时恢复有效制品缓存，每小时检查发布资料。后台按已使用的客户端、平台和架构核对发布包版本并提取 CL，CLI 同时校验清单的 SHA-512。
需要完整下载的制品写入运行数据目录下 `antigravity/` 中的匿名临时文件，解析结束或取消后释放。
版本、CL 和核验时间绑定同一制品。缓存每 24 小时续期，保留 30 天及原核验时间。Provider 在缓存写入成功后整组发布画像，失败保留当前画像。
发布资料单独记录最新观测，供管理端展示。

互联同步使用账号出口的受管 HTTP 客户端，不跟随跳转；网络等待不持有数据库事务。
运行期排程、并发预算、连接失效和观测提交见 [CPR 互联观测](#cpr-互联观测)，失败遵守退避及上游 `Retry-After`

Daemon 每次运行持有独立的取消与成功进度上下文，实际工作或依赖检查成功后由 owner 上报。
Host 据此清除连续失败与当前错误、重置重启退避，并保持 `Running`；仅重启不会恢复健康，
已退出运行的通知不影响新运行。周期任务按调度间隔检查成功新鲜度，daemon 的空闲或长任务
不受重启退避时长限制，运行中的依赖健康由相应探针和业务 owner 负责

预热与备份按部署时区解释本地时刻，缺失时刻跳过、重复时刻取较早一次。
预热由 Store 在运行设置记录中持久化 UTC 执行游标，只领取晚于游标的时刻，重启或回拨不重复执行历史时段。
游标独立于管理配置的替换与版本发布；取消仍沿既有 worker lease 生命周期释放。
备份设置中的时区仅记录游标来源，切换后从当前时刻重算未来游标，不补跑旧计划。
游标重算核对启停、Cron、来源时区及旧游标；任务入队与游标推进同事务提交，冲突时只跳过任务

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

周期任务的 Redis lease 只保证单周期互斥，不构成多副本 leader 选举。备份 daemon 依赖单副本部署边界，
自更新也只替换处理请求的当前进程，因此整个应用必须保持单副本

## 11. 生命周期、安全与恢复

### 启动与关闭

启动只有在配置、PostgreSQL、Redis、Provider、Core、Admin、API 和 Worker 全部初始化成功后才进入服务。
Core 与 Store 在各自的探针上声明接收请求所需的依赖。API 的就绪检查只运行这些探针，
综合健康检查另纳入 Host 文件日志与关键 Worker 状态，并记录故障变化。
插件兼容检查使用本地运行版本；远端发行查询由管理端版本与更新操作按需触发，不阻塞启动。
客户端下载解析由 Host 的 `ClientDistributionResolver` 实现，组合根注入 Admin；只在管理员请求时访问外部来源，
不阻塞启动。失败时使用官方稳定地址，临时直链不持久化或代理下载，字段与来源规则见 [客户端下载 API](api.md#windows-客户端下载)

Host 对管理端重启、OS 关闭信号和内部取消使用统一策略：停止监听并拒绝新连接注册，
不等待存量会话，随后在独立预算内取消并等待 Worker 排空队列和完成后台清理。
额度查询、目录同步和冻结探测在关闭时取消，OAuth 刷新停止领取新账号，宿主在关闭预算内等待已开始的令牌交换和写回。逾期任务终止时记录任务标识。
剩余连接随进程退出终止。观测队列和费用 writer 分别收尾，费用被 Store 接管不代表已写入 PostgreSQL；
排空超时、持续写入失败或进程异常退出时，未落库的观测和费用都可能丢失。
重启不恢复内存费用队列，也不执行隐式业务重放；费用接管与幂等写入边界见[Client Key 结算](#client-key-限额与结算)。
Compose 的 `stop_grace_period` 必须覆盖后台关闭预算并留出进程清理余量

### 凭据、日志与诊断

- Provider credential 以 Provider schema 的明文 JSON 保存在 PostgreSQL；数据库和备份必须按敏感数据保护
- `host.logging.oauth_recovery` 默认关闭，开启后将 OAuth 原始 AT/RT 写入独立文件；
  与普通文件日志开关分别控制，不输出到普通日志或 stdout。`.runtime/logs` 同样属于敏感数据
- `host.logging.request_dump` 默认关闭；开启后独立请求转储包含原始请求头和正文，
  可能包含密钥及用户内容，只能在明确的排障范围内使用，不能作为普通日志公开。
  HTTP 数据面在鉴权和解码前按入口 ID 捕获已消费的原始字节，响应沿消费过程捕获；不为转储预读或
  排空正文，取消、读取错误或未消费的正文标记为不完整
- 所有接口的日志与诊断观测接收均不得等待队列空位或输出 I/O，请求侧只承担有界采集与入队开销
- Host 拥有文件日志写入、轮转、保留和关闭流程。文件日志按条数与字节限制内存，WARN / ERROR
  另有预留额度；单个输出使用 FIFO 和后台批量缓冲，正常关闭时排空并同步。
  容量耗尽或输出关闭的记录不回退到请求线程同步输出，缺口通过健康状态持续报告；
  压缩或清理失败不能伪装成保留完成。
  配置、保留窗口和容量规划见 [日志与持久化](../deploy/README.md#持久化与备份)
- Provider 将安全诊断的阶段、原因码与消息独立于错误大类和发送状态传入 Core；
  `attempt.failed` 保存这些字段，最终错误记录优先持久化诊断消息。重试包装不能覆盖底层诊断，
  也不能因为错误更详细而改变已有重试安全边界
- 默认诊断区分 transport 采集的真实头部与用户 JSON；未知 map 的键和值均不原样保留，
  嵌套的同名 header 不获得头部白名单权限。诊断下载保留已存 trace 事件 data 与错误原因，
  在服务端按实际凭据与认证合同重新脱敏，不因历史 `sanitized` 标记而信任旧正文。
  普通详情不传输时间线，采集或导出丢失的信息必须明确标记，接口范围见 [诊断与恢复关联](api.md#诊断与恢复关联)
- Core 集中管理诊断事件预算、关键事实保留与阶段计数；Provider 在既有解析和状态决策边界提取安全事实，
  协议字段提取集中在所属 Provider 的诊断模块，调用点不重复解释字段或重试规则。
  管理用例集中归纳缺口，API 对同一份脱敏文档生成 ZIP、结构化 JSON 与文本摘要，前端只负责下载。
  关键事实复用请求现有 trace JSON 持久化，ZIP 不另行存储；预算和字段合同见诊断接口章节
- 真实 secret 不进入普通日志、Debug、fixture 或 audit details；明文只能通过账号导出、Key reveal 等明确的敏感 Admin 合同返回
- OAuth pending flow 使用有期限、带 owner 的一次性 claim；事务成功后才消费，失败释放 claim

### 在线更新与回滚

在线更新校验 Release host、大小、SHA-256、归档路径和发行身份，并只允许同一大版本内更新。
下载阶段不以插件合同不兼容阻止安装。重启前由 Admin 检查已安装发行与启用插件，返回绑定发行摘要和配置版本的确认快照。
Host 在重启操作锁内重新检查，Admin 复核风险确认与配置版本，不改写插件配置；重启后 Runtime 逐实例加载并隔离失败。
重启受理后保持排他状态与跨进程文件锁，直到旧服务释放；延迟触发关闭仅用于送达受理响应。
二进制部署的替换进程通过交接管道等待旧服务及更新锁释放后才继续启动；旧进程异常退出同样会关闭管道。
更新与回滚在文件交换前后复核同一插件配置版本，失败或取消时恢复二进制、Web 与官方插件目录

Host 在受理时持久化任务并转交后台执行，任务持有操作锁与终态写入责任，不依赖 HTTP 请求的生命周期。
状态文件记录操作结果，SSE 终态在状态落盘后发送，Host 关闭与任务析构都必须收敛状态

安装状态由 Host 对照启动时的发行文件指纹、磁盘文件与安装记录校准，历史成功记录本身不构成待重启事实。
二进制、Web 资源、官方插件目录及回滚备份须整体匹配，无法核实的备份不参与回滚

通道是单次查询或安装的参数，不持久化偏好，默认按运行版本推导。
Host 从更新仓库 `main:release/version.yaml` 的 `published` 选择候选。发布工作流持有仓库级发布锁，校验公开 Release 和平台附件后，按当前文件 SHA 合并本次版本对应的通道，不覆盖构建版本或回退已发布候选
实例共享通道表，按精确 tag 缓存至多五份 Release 详情。版本接口只读本地状态，摘要与详情都须核对更高候选的发行身份、平台包和校验文件。
查询合并并发读取，原始文件和 API 各自限流；单轮元数据请求含排队最多 20 秒，通道表限 128 KiB，Release 限 4 MiB。
安装在下载前固定通道、目标和校验值，安装包是最后一项远端资源；校验、替换和重启只依赖本地发行文件。
Admin/API 只转发策略事实，前端分别展示运行版本、通道候选与待生效版本

### 数据库恢复

Store 在同一可重复读快照下导出业务表和已发布小时汇总，排除请求、诊断、审计及可重建投影的数据。
原生全局小时总量转换为 `usage_contribution`，以备份 ID 隔离贡献身份，与插件维护的贡献一同保留；
恢复后重建原生投影不会删除这些历史基线，新请求继续追加。此归档不改变在线历史清理的统计撤销语义

导出进程、快照事务和压缩文件由同一次任务持有；取消、15 分钟超时或失败会终止子进程并删除部分文件。
压缩后限额和 SHA-256 覆盖实际上传字节，完整 schema 与迁移记录保留在归档内

恢复 PostgreSQL 前须停止应用。关闭计划只阻止新任务，Worker 仍可恢复任务并删除远端对象。
离线核对非终态任务、计划游标和到期清理条件，再验证对象存储并恢复计划。步骤见[人工恢复数据库](../deploy/README.md#人工恢复数据库)

## 12. 修改与验收

| 改动内容 | 所属边界 |
| --- | --- |
| 入口解码与规范化、客户端连接和协议交付 | API |
| 跨层共享的纯协议解析、能力事实与结构转换 | `gateway-protocol` |
| 路由、准入、重试、交付及结算时序 | Core |
| 所选账号的认证、上游身份、转换编排与实际传输 | Provider |
| 管理用例、校验与提交后发布 | Admin |
| 持久化、原子约束与存储适配 | Store |
| 进程启动关闭、受管资源与后台任务监督 | Host |
| 插件 RPC、调用关联与调用资源回收 | Runtime |

协议转换见 [Provider 与协议边界](#5-provider-与协议边界)，资源生命周期与失败保证见[状态所有权](#8-状态所有权)。扩展现有合同，避免增设平行状态机或跨层旁路

### 后端自审

提交前沿受影响的完整调用链复核最终差异，不能只读新增函数或等待 CI、PR 审查者发现问题。按改动涉及的职责检查：

- **职责归属**：说明业务决定由哪个模块负责、哪些层只传递合同或投影结果，对照 [Workspace 边界](#3-workspace-边界) 与现有同类路径，避免调用方重新解释被调用方已拥有的规则
- **事实与状态**：同一解析、校验、错误分类和业务规则复用所属模块的实现；检查新增字段、缓存、标志或状态机能否由已有状态推导，避免多个可写来源。必要缓存明确更新、失效与并发约束
- **失败与资源**：从成功、错误、取消和超时出口核对事务、锁、连接、任务与租约的释放；涉及异步清理时确认返回后的下一次操作不会被尚未完成的清理误挡
- **并发与副作用**：按实际改动核对 revision、幂等、重试、部分成功与过期结果，明确谁提交状态、谁发布变化、谁负责重试，不在不同层重复补偿或放宽既有隔离合同
- **必要性与验证**：删除本次引入的重复分支、无用转换、死代码和无明确职责的转发包装；保留特殊分支需说明真实场景。测试覆盖可观察结果与失败条件，不靠增加防御代码或改弱断言让检查通过

在 PR 中简述与本次变更相关的归属、复用判断和验证结果，标明仍未覆盖的边界；无需复制整张检查清单，也不借自审扩大为无关重构

### 验证命令

组合根的 workspace architecture tests 检查成员清单、依赖 DAG、公开模块面、源码纪律以及生产/测试模块镜像关系；
全部 workspace 成员同时参与同级 owner 的依赖环检查；内置 Provider 的共同 owner 使用一致目录，计价模块禁止反向依赖所在 Provider 的其他内部 owner；
具体行为边界由各 crate 集成测试维护

后端验证从 `backend/Cargo.toml` 执行，仓库根目录没有 Cargo manifest：

```bash
cargo +1.99.1 fmt --all --manifest-path backend/Cargo.toml -- --check
RUST_MIN_STACK=16777216 cargo +1.99.1 clippy --manifest-path backend/Cargo.toml --all-targets --all-features --locked -- -D warnings
RUST_MIN_STACK=16777216 cargo +1.99.1 nextest run --manifest-path backend/Cargo.toml --test main --locked --no-tests fail
```

测试使用 [nextest](https://nexte.st/docs/installation/pre-built-binaries/)，版本与[质量工作流](../.github/workflows/_quality.yml)一致
各 crate 的 `main` 测试入口统一构建，用例跨 crate 并发执行；本地默认按可用 CPU 数调度，
CI 使用 `--test-threads 8` 并发推进数据库、子进程和网络等待
局部验证可追加 `-E 'package(=gateway-store) & test(/^redis::/)'` 等过滤条件；资源受限时用
`--test-threads 4` 限制同时运行的用例数，编译并发另由 `--build-jobs` 控制
未安装 nextest 时可使用 `cargo +1.99.1 test --manifest-path backend/Cargo.toml --test main --locked`，
同样设置 `RUST_MIN_STACK=16777216`；该入口只在单个测试二进制内并发，跨 crate 依次运行

线程栈设置与当前 CI 一致。Store 与插件 Runtime 的 PostgreSQL/Redis 集成测试需按
[本地测试库](../backend/migrations/README.md#本地测试库) 配置专用服务；未设置环境变量时，本地相关测试会跳过。
其他检查与界面验证按 [贡献与审查](../CONTRIBUTING.md#验证) 执行

独立插件的本地构建与验证入口见[开发指南](development.md)

文档更新条件、内容归属与行文要求见[文档职责](../CONTRIBUTING.md#文档职责与更新条件)
