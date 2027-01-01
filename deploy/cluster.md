# 多节点部署

单机用 `serve`。集群先执行一次 `migrate`，再启动 Gateway 和 Worker，各至少一个实例

**单机升级先看[迁入步骤](#单机迁入)**。首个常驻角色启动即绑定业务库、部署 ID 和时区，此后无法直接改回单机

| 任务 | 入口 |
| --- | --- |
| 新建部署 | [部署拓扑](#部署拓扑) · [准备资源](#准备资源) · [准备配置和密钥](#准备配置和密钥) · [进程环境变量](#进程环境变量) · [启动与验收](#启动与验收) |
| 配置直连地址 | [主机与端口映射](#普通主机或同机多进程) · [Docker Swarm](#docker-swarm) · [Kubernetes](#kubernetes) |
| 运行维护 | [评估共享存储容量](#评估共享存储容量) · [日常监控](#日常监控) · [变更和扩缩容](#变更和扩缩容) · [故障与恢复](#故障与恢复) |

## 部署拓扑

所有常驻实例共享同一套 PostgreSQL 和 Redis。下图以两个 Gateway 和一个 Worker 为例

```mermaid
flowchart LR
  Client[客户端和管理端] --> Entry[负载均衡]
  Entry --> A[Gateway A]
  Entry --> B[Gateway B]
  A <-->|CPR 或网格提供双向 TLS| B
  A & B --> Up[上游服务]
  A & B --> PG[(PostgreSQL)]
  A & B --> Redis[(Redis)]
  W[Worker] --> PG
  W --> Redis
  W -. 账号维护 .-> Up
  W -. 备份 .-> Object[(S3 / R2)]
  M[migrate] --> PG
```

- **业务入口**　只向就绪的 Gateway 转发 HTTP、SSE 和 WebSocket 流量。Worker 执行共享后台任务，对外只提供健康探针
- **内部通道**　每个 Gateway 都要有独立的内网地址。当下一轮请求到达 Gateway B 时，B 可以直连 Gateway A，[复用 A 持有的上游 WebSocket](../docs/architecture.md#跨节点复用原连接)。无需配置会话黏性
- **部署方式**　同一版本的二进制或容器镜像可由进程管理器或编排平台启动。多个进程可以在同一台主机运行。要承受主机故障，需将同一角色的副本分散到不同主机，并保障入口和共享存储的可用性

各角色的分工与故障边界见[系统架构](../docs/architecture.md#部署角色)

### Gateway 中继加密模式

Gateway 仅从环境变量 `CPR_GATEWAY_RELAY_MODE` 读取模式，默认 CPR 双向 TLS 1.3，不读 `config.yaml`

| 模式 | Gateway 间通道 | 中继证书 |
| --- | --- | --- |
| 默认或 `native` | CPR mTLS | 每个 Gateway 都要挂载 `ca.crt`、`tls.crt` 和 `tls.key` |
| `mesh` | 服务网格提供 mTLS | 无需挂载，CPR 忽略 `CPR_GATEWAY_TLS_DIR` |

**仅在网格强制双向 TLS、只允许同一部署的 Gateway 互连且禁止绕过代理时使用 `mesh`**。Gateway 到本机代理间无 CPR 加密，CPR 不校验网格策略。其他情况保留 `native`，证书或握手失败不会自动切换

两种模式均保留客户端 HTTPS、上游 TLS、部署密钥及一次性委托校验。**所有 Gateway 须同模式**，混用时探针正常也无法跨模式续接

切换或回退须先停流并排空全部 Gateway。回退 `native` 前备齐中继证书。统一改环境变量并重启，通过[跨节点续接验收](#验收后接入流量)再恢复流量

### 按需检查中继

在接入流量前或排查续接故障时，管理员可让指定 Gateway 向另一实例发起一次无业务探测。两种模式都使用当前登记的中继地址和端口。进程运行期间可重复检查，无需重启

1. 通过可信管理通道分别访问 A、B，确保请求固定到对应实例。在两端以管理员身份调用 `GET /api/admin/system/version`，记下各自的 `data.instanceId`。进程重启后重新取值
2. 在 A 调用 `POST /api/admin/system/relay/probe`，以 `application/json` 提交 `{"targetInstanceId":"<B 的实例 ID>"}`。再从 B 向 A 做一次
3. 分别核对 `data.sourceInstanceId`、`data.targetInstanceId` 与预期方向一致，两个方向的 `data.success` 都须为 `true`。失败时查看[失败阶段](../docs/api.md#中继探测)。滚动升级期间还要确认对端版本支持该探测

原生模式会新建完整的双向 TLS 连接。网格模式核对实例和随机应答，仍须在网格侧确认两个方向的身份、加密和隔离。探测不影响本机就绪，也不能证明上游连接可续接

## 单机迁入

1. 备份业务库、配置、运行目录中的 `identity_hmac_secret` 和插件资料，验证可恢复。核对时区、未完备份、费用及目标机插件兼容性
2. [准备资源](#准备资源)与[配置和密钥](#准备配置和密钥)，沿用原业务库、时区及身份密钥，暂不启动
3. 停流，等请求与任务收尾。停全部单机进程、隔离旧写入方。确认旧请求、租约和 RPM 窗口结束后保存最终快照
4. [迁移并启动](#启动与验收)，核对账号、Key、限额、统计及插件后恢复流量

新 Redis 命名空间不接续旧连接、亲和、冷却及排队状态，须重新登录。退回单机用迁入前匹配快照，**严禁清除部署绑定**

## 准备资源

| 资源 | 要求 |
| --- | --- |
| PostgreSQL | 16+，每部署独占业务库，迁移需 DDL 权限。插件及重置卡依赖会话级 advisory lock，禁用事务级连接池 |
| Redis | 共用可写主节点，启用持久化、`noeviction`、Lua、发布订阅。多资源操作须原子执行，不支持 Redis Cluster 跨槽分片 |
| 客户端入口 | 负载均衡指向 Gateway HTTP 端口。按[公网访问](README.md#公网访问)配置 TLS、Origin、请求头、流式及 WebSocket Upgrade。禁用响应缓冲与自动重试，限制管理端和探针来源 |
| Gateway 内网 | 每实例独立 TCP 端点，仅供同部署 Gateway 直连，禁止对外开放 |
| 目录 | 每进程独立可写的运行、临时及日志目录。配置和密钥只读，日志按需持久化，无需共享写盘 |
| 备份 | S3 或 R2，配兼容服务端大版本的 PostgreSQL 客户端。标准镜像内置 PostgreSQL 18 工具 |

### 评估共享存储容量

每个进程的业务连接池上限由 `store.pool.max_connections` 控制，默认 20。有私有状态的插件调用、插件维护和重置卡操作共用一个按需建立的 PostgreSQL 专用连接池，上限与业务池相同。专用连接归还前释放会话锁，清锁失败时丢弃该连接。空闲连接仍占用数据库名额

按同时存活的进程数核算连接预算，包括滚动新增和仍在排空的实例。例如 3 个 Gateway 和 2 个 Worker 使用默认配置时，业务池合计最多 100 条连接。若每个进程都启用专用池，还要为专用池预留最多 100 条连接

另行预留插件状态迁移、数据库迁移、备份和运维连接。每个 Gateway 的共享队列还会按需建立至多三条 Redis 订阅连接

扩容前在隔离环境分别测量副本开销和业务负载。记录相同时间段内的成功数、错误率、请求延迟和排队时间，同时观察 PostgreSQL 连接、SQL 执行时间和 WAL 写入量，以及 Redis 命令耗时和网络流量

1. 固定请求总速率和上游耗时，只增加 Gateway，检查新增连接、心跳和配置复核的开销
2. 固定副本数，逐步增加流量，分别测试多账号选号和集中访问同一 Key 或账号。等统计队列处理完再比较每个请求的读写量，核对上游调用次数、并发峰值和账本
3. 若数据库连接接近上限或 Redis 延迟持续上升，先核对连接预算、慢查询和热点，再决定是否扩充存储资源。新增 Gateway 仍会访问同一套存储

配置版本复核和按账号范围选号的 PostgreSQL 查询各自使用一次 `store.pool.acquire_timeout_seconds` 预算（默认 5 秒），覆盖等待与查询。预算耗尽时停止等待，不沿用未确认的授权。该值还影响[业务池连接分配及锁等待上限](README.md#配置归属)，不控制整次模型请求的时长

持续出现存储不可用错误时，检查数据库锁等待和连接占用。网关会[限制同类预检的积压](../docs/architecture.md#并发等待)，因此部分请求可能在超时之前就失败。存储恢复后，网关通过后续请求自动恢复并发，无需重启实例

排延迟时在单实例临时设置 `host.logging.level` 为 `'info,gateway_store::timing=debug'`。按 `operation` 和 `outcome` 汇总 `elapsed_us`，分查取连接（`pg_accounts_acquire`）、查询（`pg_accounts_query`）及 Redis。超时或中断的未完操作为 `cancelled`。采样后恢复原级别

## 准备配置和密钥

1. 复制 [config.example.yaml](config.example.yaml) 为 `deploy/config.yaml`，填各实例可达的 `store.database.url`、`store.redis.url` 及各自 `password`。[设置管理员初始密码](README.md#设置密码)，统一 `host.timezone`，可删 Compose 专用 `services`
2. `host.listen` 须允许负载均衡及探针访问。模板默认仅本机，独立容器网络通常用 `CPR_SERVER_HOST=0.0.0.0`。标准镜像挂载至 `/app/deploy/config.yaml`，设 `api.asset_directory: '../web/dist'` 或 `CPR_WEB_DIST_DIR=/app/web/dist`
3. 两角色长期共用 `identity_hmac_secret`。迁入沿用原文件，新部署仅生成一次（32 随机字节，64 个十六进制字符，无换行）
4. `native` 用专属 `ca.crt`、叶证书链 `tls.crt` 及私钥 `tls.key`。DNS SAN 含 `cpr-gateway.internal`，同时允许 `serverAuth` 和 `clientAuth`。CA 私钥仅留签发端。[网格模式](#gateway-中继加密模式)改配网格策略。入口 HTTPS 另用证书

以下仅限新部署，在受保护且无同名文件的目录执行。用密钥系统分发，勿在命令行或日志显示内容

```sh
(umask 077 && set -C && openssl rand -hex 32 | tr -d '\n' > identity_hmac_secret)
```

## 进程环境变量

| 变量 | 作用范围与取值 |
| --- | --- |
| `CPR_CLUSTER_ID` | Gateway 和 Worker 必填且相同。1 到 63 个小写字母、数字和连字符，首尾不能是连字符。不同部署使用不同 ID |
| `CPR_IDENTITY_SECRET_FILE` | Gateway 和 Worker 必填，指向同一份身份密钥的本机路径 |
| `CPR_GATEWAY_RELAY_MODE` | 仅 Gateway 使用，默认 `native`。只有明确设为 `mesh` 才由[服务网格提供中继加密](#gateway-中继加密模式) |
| `CPR_GATEWAY_TLS_DIR` | 原生模式仅 Gateway 必填，包含三个 TLS 文件的目录。网格模式不读取此变量 |
| `CPR_CLUSTER_BIND` | 仅 Gateway 必填，内部通道本地监听的 `IP:端口`，IPv6 使用 `[地址]:端口`。端口范围为 1 到 65535 |
| `CPR_CLUSTER_ADVERTISE` | 其他 Gateway 连接本实例的 `IP:端口` 或 `主机名:端口`。省略时沿用具体监听地址。绑定 `0.0.0.0` 或 `[::]` 时必须填写 |
| `CPR_SERVER_HOST`、`CPR_SERVER_PORT` | 可分别覆盖 `host.listen.host` 和 `host.listen.port`。Gateway 在此提供业务和探针，Worker 只提供探针 |
| `CPR_DRAIN_SECONDS` | 可选，停止时等待当前执行完成的秒数，多节点默认 60，单机默认 0。另需预留[收尾时间](README.md#停止与重启) |

通告地址必须唯一指向当前实例。启动时在本机解析主机名，结果必须唯一，且其他 Gateway 能直连该 IP 和端口。Redis 登记解析后的地址。地址改变时重启对应进程

通配、组播和广播地址不能用于通告。客户端入口域名、共享虚拟 IP 或轮询多个副本的 DNS 名称都不适用。参见[不同环境的地址示例](#不同环境如何指定地址)

## 启动与验收

以下示例在三台主机上运行。每台主机的工作目录下都有 `deploy/config.yaml`，且 `codex-proxy-rs` 在 `PATH` 中。覆盖标准镜像的启动命令时保留可执行文件路径 `/app/bin/codex-proxy-rs`

| 实例 | HTTP 监听地址 | Gateway 内部通道 |
| --- | --- | --- |
| Gateway A | `10.20.0.11:8080` | `10.20.0.11:19443` |
| Gateway B | `10.20.0.12:8080` | `10.20.0.12:19443` |
| Worker | `10.20.0.13:8080`，仅探针 | 无 |

### 执行迁移

任选一台主机执行一次。迁移读取 `schema_version` 和 `store.database`，无需连接 Redis。成功退出后再启动常驻角色。若失败，按[迁移冲突排查](../backend/migrations/README.md#排查迁移冲突)处理

```sh
codex-proxy-rs migrate
```

### 启动常驻角色

在三台主机上分别设置相同的部署 ID 和身份密钥。示例使用相同的密钥挂载路径，实际路径可由各主机分别指定

```sh
export CPR_CLUSTER_ID=east-1
export CPR_IDENTITY_SECRET_FILE=/run/cpr/identity_hmac_secret
export CPR_SERVER_PORT=8080
```

在 Worker 主机上启动后台任务，无需挂载 Gateway 证书

```sh
export CPR_SERVER_HOST=10.20.0.13
codex-proxy-rs serve --role worker
```

在两台 Gateway 主机上分别启动服务。以下为原生模式的 Gateway A，启动 B 时把 `10.20.0.11` 换为 `10.20.0.12`。示例绑定了可直连的内网 IP，可以省略 `CPR_CLUSTER_ADVERTISE`

```sh
export CPR_SERVER_HOST=10.20.0.11
export CPR_GATEWAY_TLS_DIR=/run/cpr/tls
export CPR_CLUSTER_BIND="$CPR_SERVER_HOST:19443"
codex-proxy-rs serve --role gateway
```

满足[网格模式的前提](#gateway-中继加密模式)时，可在所有 Gateway 上将示例中的 `export CPR_GATEWAY_TLS_DIR=/run/cpr/tls` 替换为 `export CPR_GATEWAY_RELAY_MODE=mesh`

### 验收后接入流量

从可信网络逐个检查实例。每台主机的三个[探针](../docs/api.md#2-健康检查)正常时均返回 `204`

```sh
for host in 10.20.0.11 10.20.0.12 10.20.0.13; do
  for probe in livez readyz healthz; do
    curl -sS -o /dev/null -w "$host /$probe %{http_code}\n" "http://$host:8080/$probe"
  done
done
```

探针通过后，将负载均衡器的健康检查指向 `/readyz`，后端只加入 Gateway。开放业务流量前完成以下检查

| 检查项 | 操作与预期结果 |
| --- | --- |
| 流量隔离 | 入口可登录管理端，直接请求 Worker 的 `/v1/models` 返回 `404` |
| 共享状态 | 同一管理员通过两个 Gateway 都能查询到同一账号和导入任务。确认 Worker 能处理已启用的后台任务 |
| 流式请求 | 使用测试 Key 分别访问两个 Gateway，核对响应终态、共享限额和费用 |
| 中继双向可达（可选） | [分别从 A 和 B 探测对端](#按需检查中继)，核对方向和结果 |
| 跨节点续接 | 使用 OpenAI 上游 WebSocket 时，用同一 Key 和会话在 A 完成首轮，再向 B 提交带 `previous_response_id` 的增量。确认两轮使用同一条上游连接。探针成功不能证明内部地址可达或证书匹配 |
| 网格模式隔离 | 在网格侧确认两个方向均使用 mTLS，并验证同一网格中的其他服务和绕过网格的直连均无法访问中继端口 |

## 不同环境如何指定地址

下面只列出 Gateway 的地址配置。平台负责提供可达的实例地址，CPR 不需要编排平台的访问令牌

### 普通主机或同机多进程

- 不同主机各有内网 IP 时，直接按[启动示例](#启动与验收)绑定本机内网地址
- 同机测试可分别绑定 `127.0.0.1:19443` 和 `127.0.0.1:19444`。同机的 Gateway 和 Worker 还需分别指定不同的 `CPR_SERVER_PORT` 和运行目录。回环地址仅适用于所有 Gateway 共用同一个网络命名空间的情况
- 端口映射时，例如容器内监听 `0.0.0.0:9443`，另一台主机通过 `10.20.0.11:19443` 访问该容器，分别填入 `CPR_CLUSTER_BIND` 和 `CPR_CLUSTER_ADVERTISE`。映射须固定指向这个实例并透传 TCP

### Docker Swarm

将 Gateway 加入同一条可跨节点直连的 [overlay 网络](https://docs.docker.com/engine/swarm/networking/)。在只有一条业务网络时，可以利用 [Swarm 服务模板](https://docs.docker.com/reference/cli/docker/service/create/#create-services-using-templates)为任务设置独立主机名，在创建 Gateway 服务时加入以下参数

```sh
--hostname '{{.Task.ID}}' \
--env 'CPR_CLUSTER_BIND=0.0.0.0:19443' \
--env 'CPR_CLUSTER_ADVERTISE={{.Task.ID}}:19443'
```

确认容器内的任务主机名只解析到本任务的业务网络 IP，并从另一个节点验证直连。多网卡环境由启动程序显式选定地址。内部端口留在私网，避免通过服务 VIP 或 routing mesh 转发

### Kubernetes

可以使用 [Downward API](https://kubernetes.io/docs/concepts/workloads/pods/downward-api/) 注入当前 Pod 的 IP。下面是 IPv4 网络的 Gateway 容器环境变量片段。[变量引用按声明顺序展开](https://kubernetes.io/docs/tasks/inject-data-application/define-interdependent-environment-variables/)，所以先定义 `POD_IP`

```yaml
env:
  - name: POD_IP
    valueFrom:
      fieldRef:
        fieldPath: status.podIP
  - name: CPR_CLUSTER_BIND
    value: "0.0.0.0:19443"
  - name: CPR_CLUSTER_ADVERTISE
    value: "$(POD_IP):19443"
```

IPv6 网络分别使用 `[::]:19443` 和 `[$(POD_IP)]:19443`。Service 只承担业务入口。按实际网络策略允许 Gateway 之间直接访问内部端口，按主机分散同一角色的副本

## 日常监控

| 信号 | 核查 |
| --- | --- |
| 就绪、重启、CPU、内存、连接、排队 | 持续未就绪先查配置版本、日志、PostgreSQL 及 Redis 协调标记。任一就绪 Gateway 均可登录和管理 |
| 排队积压 | 用 Redis `TIME` 取当前毫秒，执行 `ZCOUNT codex-proxy-rs-<id>:wait:<scope>:live (<当前毫秒> +inf`。开区间排除过期队位，`scope` 取 `client`、`account` 或 `account-reserved` |
| 频繁 `http2_ws_budget_exhausted` | 查[快速建连等待预算](../docs/api.md#openai-websocket-连接池)。延长会推迟 HTTP 回退 |
| 跨节点续接失败 | 查前轮上游 WebSocket、双方中继模式和地址登记，再[双向探测](#按需检查中继)。原生查证书，网格查身份与策略 |

## 变更和扩缩容

部署方统一更新、回滚与重启。按活跃请求、长连接及排队耗时扩缩 Gateway，按可领任务及处理耗时扩缩 Worker。扩容不提高 Key、账号或代理总上限

### 原生中继证书轮换

`ca.crt`、`tls.crt`、`tls.key` 整组在线替换，无需重启。可原子切换 `CPR_GATEWAY_TLS_DIR` 指向的符号链接。换 CA 时每步确认全部实例已加载再继续

1. 在所有实例的 `ca.crt` 中同时保留新旧信任根
2. 换用新 CA 签发的证书链和配套私钥，核对各实例加载日志中的叶证书指纹 `certificate_sha256`
3. 确认跨节点续接正常后，移除旧信任根

- **加载**　每 5 秒检查，变化后复读并验证证书链、域名、双向用途和私钥。仅新连接使用新配置
- **失败**　按日志 `stage` 定位。旧配置有效则沿用，未生效证书自动重试。旧链也失效则拒绝新原生中继连接，下次心跳撤销地址，恢复后重登
- **探活**　换证后向最近委托对端之一发起完整双向 TLS 握手并核对实例 ID。无记录跳过，超时 2 秒，失败只告警。旧版可能无法应答。可临时启用 `gateway_host::socket_relay::tls=debug` 查握手和对端指纹。探活不创建或核销委托，仍须[验证业务续接](#验收后接入流量)

### 替换实例

1. 摘除旧 Gateway，确认流量切走。观察在途请求，尽量等队列清空再发 `SIGTERM`。排空只等已开始的执行，排队请求可能返回 `503`，连接不能转移
2. 逐个终止并等待退出。宽限期须大于 `CPR_DRAIN_SECONDS` 加 `host.worker_shutdown_timeout_seconds`（默认共 90 秒），另留摘流和退出余量，长流按需延长
3. 文件配置变化须替换实例，[中继换证](#原生中继证书轮换)除外。身份密钥和时区关系会话与账期，保持不变

### 升级与回滚

| 情况 | 操作 |
| --- | --- |
| 迁移编号和校验和相同 | 确认新旧版本能共用 Redis 键、内部协议、插件和业务数据后，逐个替换实例 |
| 发布说明确认支持从当前结构滚动升级 | 按下方步骤执行新版的 `migrate --rolling`，再逐个替换实例 |
| 其他升级 | 停流、排空并停止旧实例，暂停自动拉起，离线运行新版的 `migrate` 后再启动新版 |
| 回滚 | 若目标版本仍兼容当前存储和部署协议，直接替换程序，保留已执行的迁移。否则停流，恢复同一时间点的业务库以及匹配的程序、密钥和[协调状态](#协调存储丢失或回档) |

#### 只读预检

对已初始化的多节点数据库，使用准备部署的程序执行 `codex-proxy-rs migrate --check`。输出中的 `database` 是库中最后一条迁移的编号，`target` 是该程序内置的末尾编号

| 退出码为 0 时的输出 | 数据库层面的下一步 |
| --- | --- |
| `schema=current` | 迁移历史一致，跳过迁移 |
| `schema=rolling` | 待执行的迁移符合[整批兼容声明](../backend/migrations/README.md#滚动迁移)，按下方步骤升级 |
| `schema=rollback` | 数据库领先一个兼容批次，可直接启动该程序，保留当前数据库 |

非零退出时停止滚动操作，检查连接、集群初始化状态和[迁移历史](../backend/migrations/README.md#排查迁移冲突)。预检只读取 PostgreSQL 快照中的迁移记录和集群初始化标记，不逐表比对结构。发布前另行确认 DDL 权限、锁竞争风险，以及各版本的 Redis 键、内部协议、插件和业务读写兼容性

#### 跨迁移版本滚动升级

1. 备份数据库。用各版本的 `--help` 确认 Gateway、Worker 和插件命令使用的程序均支持 `migrate --check` 和 `migrate --rolling`。首次启用时先在相同迁移集上换完支持该机制的程序
2. 新版预检返回 `schema=rolling` 后，选一台主机执行新版的 `codex-proxy-rs migrate --rolling`。失败时停止发布，核对迁移历史和锁等待，切勿在有流量时改用普通 `migrate`
3. 分别用新版和旧版执行 `migrate --check`，预期依次为 `schema=current` 和 `schema=rollback`。预留替换容量，先启动新实例，确认 `/readyz` 返回 `204`，再按[替换实例](#替换实例)摘除旧实例。逐个完成两个角色的替换，核对跨节点请求、费用和后台任务
4. 回滚前用目标程序再次预检。确认仍兼容后逐个换回旧程序，不执行降级 SQL。下一批迁移前先确认所有旧程序已退出且回滚窗口已结束。连续执行两批会让最初的版本无法重启

## 故障与恢复

### 单个 Gateway 失联

先摘除故障实例，确认其他实例接流。共享存储正常即可替换。正常退出主动释放资源，强制终止按下表回收

| 观察项 | 最后一次续期后 |
| --- | --- |
| 排队请求 | 5 秒后失去队位，请求正文无法从其他实例恢复 |
| 内部直连地址 | 15 秒后过期，替换实例使用新身份登记 |
| 代理 WebSocket 占位 | 30 秒后过期。依赖旧连接的续接可能需要完整历史 |
| 计费登记 | 30 秒租期结束后由其他 Gateway 周期检查。已有终结事实时继续结算，结果不明时保留记录供核对 |
| Key 和账号执行名额 | 最长保留 10 分钟。即使替换实例已经就绪，可用并发也可能暂时低于配置值。不要手工删除占位 |

计费核对与并发回收互相独立

### 协调存储丢失或回档

若前次启动结果未知，保留原目标及隔离，撤掉恢复许可，禁止重复恢复。可以只对首台 Gateway 设置 `CPR_VERIFY_CLUSTER=1` 启动。该选项与恢复许可互斥，不运行迁移或注册。只读事务核对已初始化的部署和时区，再读取 Redis 标记。仅核同后继续常态服务，随后可以发生正常业务写入。此选项不会修复缺项。

此模式的进程退出码 41 表示 Redis 标记缺失，42 表示标记不同，43 表示部署校验失败，44 和 45 分别表示初始化期间 PostgreSQL 和 Redis 不可用，46 表示其他环境初始化错误，47 表示配置错误，48 表示核同且环境初始化完成后的启动或运行错误。49 表示无法独占或确认首进程结果。核同模式须使用独占、初始为空且同实例重启时保留的临时目录。启动前独占创建 `cpr-verify.once`，失败时只记录一字节退出码。再次启动不连库，只返回首码加 50，空占位拒绝重入。核同就绪后换回常态模板。

Redis 错误按驱动可识别类别细分，45 仅保留给未分类错误。50 为客户端构造失败。51 至 59 为连接管理器阶段，61 至 69 为读取协调标记阶段。个位 1 为地址为空或驱动配置不支持，2 为超时，3 为拒绝连接，4 为认证失败，5 为权限拒绝，6 为协议或类型不符，7 为连接中断，8 为其他服务端错误，9 为其他 I/O 错误。60 表示建连时无系统编号的其他 I/O 错误，含可能的名称解析失败。连接超时包含解析、拨号和握手时间，不单独证明某一步失败。缺项不证明整库为空。其他错误不能推断标记状态。以应用就绪核实服务状态。

在确认旧写入方全部隔离、租约风险解除、数据库无并发变更且新目标为唯一空库后，可以由首台 Gateway 执行下文第 4 步的缺项恢复。仅为这次启动设置 `CPR_RECOVER_EMPTY_REDIS=<部署 ID>/<截止 Unix 秒>`，剩余时间须为 1 至 900 秒。将独占可写目录挂到 `/run/cpr-recovery`，仅供本次使用，进程重启后必须保留该目录。停用其他副本和自动替换，锁定目标与网络路由。禁止把开关加入常态模板。

进程先独占创建空文件 `used`，随后在只读事务内核对已初始化的部署和时区，沿现有连接读取协调代次。Redis 原子检查时间及当前逻辑库为空，首次写入后沿用原校验。数据库须为独立部署的协调库。启动成功后撤销开关及临时挂载，再按常规启动。拒绝或失答时保留停写，核对原目标，不要删除占位或重复授权。已有匹配代次时使用常规启动。此操作无法恢复其他丢失的状态。

Redis 的 `codex-proxy-rs-<id>:coordination:v1` 必须与 PostgreSQL 的 `runtime_settings.coordination_generation` 一致。首次初始化完成后，重启不会自动重建丢失的标记。即使标记存在，[异步复制切主仍可能丢失锁](https://redis.io/docs/latest/develop/clients/patterns/distributed-locks/)

1. 遇到切主、局部丢键、回档或[业务库恢复](README.md#备份与恢复)，先暂停入口与自动拉起，停止全部副本，隔离旧数据库、旧 Redis 主节点和所有旧写入方。无法确认旧业务停止时，保持停流
2. 核对还可能执行的上游调用、备份对象、任务代次和未结算费用。确认旧占位已释放或过期。无法重建状态时，至少等到最后一次可能续租后的完整请求租约期（10 分钟）和 RPM 窗口都已结束。不得直接删除活跃租约
3. 执行下面的只读查询，核对恢复库的部署 ID、时区、协调代次和初始化状态

   ```sql
   SELECT cluster_id, cluster_timezone, coordination_generation, coordination_initialized
   FROM runtime_settings WHERE id = 1;
   ```

4. 如果原 Redis 状态完整且标记匹配，保留原状态。仅当业务库已初始化、旧写入方全部隔离、旧租约风险解除且目标是全新空协调库时，才可用受控 Redis 客户端执行 `SET codex-proxy-rs-<id>:coordination:v1 <coordination_generation> NX`，不设置过期时间。若已有不同值，立即停止并核对来源，不得覆盖。重建标记不能找回已丢失的会话、续接、锁或冷却记录
5. 先启动少量实例，核对就绪、配置、队列、账本和任务，再恢复其余副本与流量。对 `client_api_key_pending_charges` 中 `needs_review` 为真的记录，按原请求 ID 对照 `attempts` 中的观测时间、已知金额和上游账单。不要因缺失用量自动重发或记零
