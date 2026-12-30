# 多节点部署

默认的 `serve` 适合单机单进程。多节点部署先执行一次 `migrate`，再启动至少一个 **Gateway** 和一个 **Worker**。即使两个角色各运行一个实例，也要按多节点方式配置

**已有单机部署请先阅读[单机迁入](#单机迁入)**。首次启动 Gateway 或 Worker 会把业务库绑定到部署 ID 和时区，绑定后不能直接改回单机启动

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

在每个 Gateway 进程上设置环境变量 `CPR_GATEWAY_RELAY_MODE`，省略时由 CPR 提供双向 TLS 1.3。该选项不从 `config.yaml` 读取

| 模式 | Gateway 间通道 | 中继证书 |
| --- | --- | --- |
| 默认或 `native` | CPR mTLS | 每个 Gateway 都要挂载 `ca.crt`、`tls.crt` 和 `tls.key` |
| `mesh` | 服务网格提供 mTLS | 无需挂载，CPR 忽略 `CPR_GATEWAY_TLS_DIR` |

选择 `mesh` 后，Gateway 与本机网格代理之间的中继数据不再由 CPR 加密。部署者必须保证双向流量都经过网格并强制 mTLS，只允许同一部署的 Gateway 身份互连，并阻止绕过代理直连中继端口。CPR 不检查网格策略。仅安装网格或允许明文入站时，请保留 `native`

两种模式都保留客户端 HTTPS、上游 TLS、部署身份密钥和一次性委托校验。原生模式下证书缺失、无效或握手失败时，CPR 不会自动切换到网格模式

**同一部署的所有 Gateway 必须使用相同模式。** 两种模式的中继握手不兼容，混用期间即使探针正常，跨模式的请求也无法复用原连接。切换或回退时先停流并排空所有 Gateway，统一修改环境变量并重启。回退到 `native` 前先备好中继证书。完成[跨节点续接验收](#验收后接入流量)后再恢复流量

## 单机迁入

1. 备份业务库、配置、运行目录中的 `identity_hmac_secret` 和插件资料，验证备份可恢复。核对原部署时区、未完成的备份任务和费用，确认目标主机能执行已安装的插件
2. 按下文[准备资源](#准备资源)和[配置与密钥](#准备配置和密钥)，沿用原业务库、时区和身份密钥。先不要启动新角色
3. 停止接收新流量，等待请求和任务收尾，停止全部单机进程并隔离旧写入方。确认旧请求、租约和 RPM 窗口已结束，再保存切换前的最终快照
4. 按[启动与验收](#启动与验收)执行迁移并启动新角色。核对原账号、Key、限额、统计和插件后再恢复流量

切换后使用新的 Redis 命名空间，用户需要重新登录。原连接、亲和、冷却和排队状态不会迁移。若要恢复单机，使用迁入前的匹配快照，切勿清除业务库的部署绑定来绕过校验

## 准备资源

| 资源 | 要求 |
| --- | --- |
| PostgreSQL | 16 或更新版本。每个部署独占业务库。迁移账号需要 DDL 权限。插件和重置卡使用会话级 advisory lock，连接必须保留 PostgreSQL 会话语义，不能使用事务级连接池 |
| Redis | 所有实例连接同一个可写主节点。启用持久化和 `noeviction`，允许 Lua 和发布订阅。协调脚本原子访问多个资源，不支持 Redis Cluster 跨槽分片 |
| 客户端入口 | 负载均衡器连接 Gateway 的 HTTP 端口。按[公网访问](README.md#公网访问)配置 TLS、Origin、请求头、流式传输和 WebSocket Upgrade，关闭响应缓冲与自动重试。限制管理端和探针的访问来源 |
| Gateway 内网 | 每个 Gateway 具有其他 Gateway 能直接访问的独立 TCP 端点。只允许本部署 Gateway 相互连接，禁止将内部端口公开给客户端 |
| 实例目录 | 每个进程单独使用可写的运行目录、临时目录和日志目录，按需持久化日志。配置和密钥只读。无需共享可写文件系统 |
| 备份 | 使用备份时准备 S3 或 R2，并提供兼容服务端大版本的 PostgreSQL 客户端。标准镜像内置 PostgreSQL 18 备份工具 |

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

排查延迟时，可在单个实例将 `host.logging.level` 临时设为 `'info,gateway_store::timing=debug'`。按 `operation` 和 `outcome` 汇总 `elapsed_us`，区分取连接（如 `pg_accounts_acquire`）、执行查询（`pg_accounts_query`）和 Redis 操作。外层超时或请求中断时，未完成的操作记录为 `cancelled`。高并发下日志量较大，采样后恢复原级别

## 准备配置和密钥

1. 以 [config.example.yaml](config.example.yaml) 为模板准备 `deploy/config.yaml`。填写各实例可达的 `store.database.url`、`store.redis.url` 和各自的 `password`，按[密码要求](README.md#设置密码)设置管理员初始密码。统一 `host.timezone`，可移除 Compose 专用的 `services` 段
2. 配置 `host.listen`，让负载均衡器和健康检查能访问对应端口。使用标准镜像时，把配置挂到 `/app/deploy/config.yaml`，设置 `api.asset_directory: '../web/dist'` 或 `CPR_WEB_DIST_DIR=/app/web/dist`。默认模板只监听本机，容器使用独立网络时通常设置 `CPR_SERVER_HOST=0.0.0.0`
3. 新部署只生成一次 `identity_hmac_secret`，内容为 32 字节随机值编码成的 64 个十六进制字符，不加换行。两个常驻角色共用并长期保管这个文件。迁入时必须沿用原文件
4. 原生模式下，给 Gateway 准备本部署专用的 CA 信任根 `ca.crt`、叶证书链 `tls.crt` 和私钥 `tls.key`。叶证书的 DNS SAN 包含 `cpr-gateway.internal`，允许 `serverAuth` 和 `clientAuth`。CA 私钥只留在签发端。选择[网格模式](#gateway-中继加密模式)时，按要求配置网格策略，无需准备中继证书。入口 HTTPS 使用独立证书

下面的命令只用于新部署，在受保护且尚无同名文件的密钥目录中执行。通过密钥管理系统分发文件，避免在命令行或日志中显示内容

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

可直接参考[原生 Kubernetes 示例](examples/kubernetes/cluster.yaml)。它用 Gateway 与 Worker 两个 `OrderedReady` StatefulSet、有序逐 Pod 更新和每 Pod 独立 `emptyDir`，没有 PVC 依赖。Gateway 用 Downward API 通告每个 Pod 唯一 IP，支持 IPv4；IPv6 集群需将绑定与通告地址改为 `[::]:19443` 与 `[<Pod IPv6>]:19443`，不能直接套用 `status.podIP` 的 IPv4 示例。`topologySpreadConstraints` 尽量分散同角色副本，但不保证跨主机。Gateway Service 只转发业务端口；清单不限制 19443 的网络可达性，部署者需按网络环境配置 NetworkPolicy 或等效隔离，只允许 Gateway 互连。Worker 只运行后台角色，不接客户端入口。示例使用公开 GHCR 镜像 `ghcr.io/zyycn/codex-proxy-rs:3.70.1-rc.4`，标签按 registry 实际发布形式不带 `v`

先创建或复用 `codex-proxy-rs` 命名空间，再在该命名空间创建三个 Secret：`cpr-runtime-config` 的 `config.yaml` 键放受管运行配置，`cpr-identity` 的 `identity_hmac_secret` 键放同一部署长期复用的身份密钥，Gateway 专用 `cpr-gateway-relay-tls` 的 `ca.crt`、`tls.crt`、`tls.key` 键供原生 mTLS 使用。只在受管秘密来源准备和引用这些文件，不把值写入命令、清单或 Git。首次部署可从受保护的本地文件创建 Secret：

```sh
kubectl create namespace codex-proxy-rs
kubectl -n codex-proxy-rs create secret generic cpr-runtime-config --from-file=config.yaml=deploy/config.yaml
kubectl -n codex-proxy-rs create secret generic cpr-identity --from-file=identity_hmac_secret=/protected/identity_hmac_secret
kubectl -n codex-proxy-rs create secret generic cpr-gateway-relay-tls --from-file=ca.crt=/protected/ca.crt --from-file=tls.crt=/protected/tls.crt --from-file=tls.key=/protected/tls.key
```

所有角色必须共享同一部署 ID、时区、PostgreSQL、持久且同代 Redis 与只读身份密钥；数据库和 Redis 中的业务及协调状态不能放进 Pod 临时卷。每个 Pod 的运行目录仅承载可丢弃的本机临时状态、解包缓存和暂存文件，不在新旧 Pod 间共享写入

最短初次部署顺序是准备上述命名空间与 Secret、运行一次迁移、再创建常驻角色。迁移读取同一 `config.yaml` 中的 PostgreSQL 配置：

```sh
kubectl apply -f deploy/examples/kubernetes/migrate-job.yaml && \
kubectl -n codex-proxy-rs wait --for=condition=complete job/cpr-migrate --timeout=10m && \
kubectl delete -f deploy/examples/kubernetes/migrate-job.yaml && \
kubectl apply -f deploy/examples/kubernetes/cluster.yaml
```

应用有序；Job 失败时停止，不创建常驻角色，按[迁移冲突排查](../backend/migrations/README.md#排查迁移冲突)处理。未来需执行新的迁移时，按目标发行版更新 Job 镜像并重新创建一次性 Job。示例以 `/readyz` 控制接流量、`/livez` 检查进程；`/healthz` 不代替 Kubernetes 探针。Pod 终止时 Kubernetes 开始摘除端点，5 秒 `preStop` 为传播留出时间，随后 SIGTERM 触发应用排空；`CPR_DRAIN_SECONDS=60` 与 120 秒终止宽限为默认后台收尾预算留出时间

本示例只覆盖共享状态兼容的原地逐角色升级。把 `NEW_TAG` 设为目标 GHCR 标签；每次只更新一个角色，等 Gateway rollout 完成并确认其跨实例业务正常后再开始 Worker：

```sh
NEW_TAG=3.70.1-rc.4
IMAGE="ghcr.io/zyycn/codex-proxy-rs:${NEW_TAG}"
kubectl -n codex-proxy-rs set image statefulset/cpr-gateway gateway="$IMAGE"
kubectl -n codex-proxy-rs rollout status statefulset/cpr-gateway
kubectl -n codex-proxy-rs set image statefulset/cpr-worker worker="$IMAGE"
kubectl -n codex-proxy-rs rollout status statefulset/cpr-worker
```

不要同时修改两个 StatefulSet。OrderedReady 会先终止待替换 ordinal 再创建同名 Pod，因此保留另一副本可用，但不提供“先增加新容量、再摘除旧容量”的跨迁移保证。需要跨迁移或旧新代并行承载时，沿用本页“升级与回滚”中先启动新实例、验收后再摘除旧实例的路径，不用本示例代替。失败时先查看 `rollout history`，再对故障角色执行 `kubectl -n codex-proxy-rs rollout undo statefulset/cpr-gateway` 或 `kubectl -n codex-proxy-rs rollout undo statefulset/cpr-worker` 并等 rollout；若没有可回退 revision，则把该角色镜像设回已知可用标签。若控制器因坏 Pod 卡住，先确认模板已回到可用 revision，再删除该角色已确认的坏 ordinal Pod 以触发重建。回滚程序前仍需按[升级与回滚](#升级与回滚)确认数据库迁移兼容；不要删除数据库、Redis、Secret 或手工清理协调状态

## 日常监控

- 用现有监控系统采集实例就绪、重启、CPU、内存、连接和排队情况。就绪检查持续失败时，核对配置版本、实例日志、PostgreSQL 和 Redis 协调标记。登录与管理操作可经过任一就绪 Gateway
- 查看排队积压时，用 Redis `TIME` 换算当前毫秒时间戳，执行 `ZCOUNT codex-proxy-rs-<id>:wait:<scope>:live (<当前毫秒> +inf`。左侧括号表示开区间，排除已经失效的队位。`scope` 分别为 `client`、`account` 和 `account-reserved`
- 仪表盘、账号并发、导入任务和备份记录沿用现有页面。请求详情中频繁出现 `http2_ws_budget_exhausted` 时，检查[快速建连等待预算](../docs/api.md#openai-websocket-连接池)。延长该预算也会推迟 HTTP 回退
- 若跨节点续接异常，先确认前一轮使用了上游 WebSocket、两端中继模式一致，再检查地址注册和目标连通性。原生模式核对中继证书，网格模式核对双方身份和访问策略

## 变更和扩缩容

多节点由部署方统一更新、回滚和重启。按活跃请求、长连接和排队耗时调整 Gateway，按可领取任务和处理时间调整 Worker。新增 Gateway 不会提高 Key、账号或代理的总上限

### 原生中继证书轮换

原生模式下无需为换证重启 Gateway。将 `ca.crt`、`tls.crt` 和 `tls.key` 作为一组发布，例如先写好新目录，再原子切换 `CPR_GATEWAY_TLS_DIR` 指向的符号链接。确保运行中的进程能看到更新。更换 CA 时分三步，每步确认所有实例加载成功后再继续

1. 在所有实例的 `ca.crt` 中同时保留新旧信任根
2. 换用新 CA 签发的证书链和配套私钥，核对各实例加载日志中的叶证书指纹 `certificate_sha256`
3. 确认跨节点续接正常后，移除旧信任根

Gateway 每 5 秒检查一遍文件。文件变化时复读确认内容一致，并校验证书链、域名、双向用途和私钥。通过后新连接使用新配置，已有连接继续传输。更新失败时根据日志中的 `stage` 排查，上一套配置仍有效时继续使用。尚未生效的证书会自动重试。若当前证书链也失效，Gateway 拒绝新的原生中继连接，并在下次心跳撤下中继地址，恢复有效后重新登记

换证成功后，Gateway 通过中继端口向最近参与委托的一个对端发起一次完整的双向 TLS 握手，核对返回的实例 ID。没有委托记录时跳过。探活超时为 2 秒，失败只告警。滚动升级期间，旧版本可能无法应答。可临时启用 `gateway_host::socket_relay::tls=debug` 核对握手类型和对端证书指纹。探活不会创建或核销委托，仍需按[验收步骤](#验收后接入流量)验证业务续接

### 替换实例

- 先从入口摘除旧 Gateway，确认流量已切走。通过入口观察该实例的在途请求，尽量等排队请求进入执行或结束，再发送 `SIGTERM`。终止信号会停止准入，仍在排队的请求可能收到 `503`。排空时间只留给已开始的执行，其他实例无法接手原连接
- 逐个终止旧实例并等待退出。终止宽限期应大于 `CPR_DRAIN_SECONDS` 与 `host.worker_shutdown_timeout_seconds` 之和，另留出流量摘除和进程退出的余量。默认配置下两项合计 90 秒。实际预算按长流耗时调整
- 修改文件配置后替换实例。[原生中继证书轮换](#原生中继证书轮换)可在线完成。身份密钥和时区关系到会话与账期，不随版本替换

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

确认入口已停止向故障实例分流，检查其他实例能否接单。共享存储正常时可以直接替换故障实例。正常退出会主动释放资源，强制终止后各类记录按自己的期限回收

| 观察项 | 最后一次续期后 |
| --- | --- |
| 排队请求 | 5 秒后失去队位，请求正文无法从其他实例恢复 |
| 内部直连地址 | 15 秒后过期，替换实例使用新身份登记 |
| 代理 WebSocket 占位 | 30 秒后过期。依赖旧连接的续接可能需要完整历史 |
| 计费登记 | 30 秒租期结束后由其他 Gateway 周期检查。已有终结事实时继续结算，结果不明时保留记录供核对 |
| Key 和账号执行名额 | 最长保留 10 分钟。即使替换实例已经就绪，可用并发也可能暂时低于配置值。不要手工删除占位 |

例如一个上限为 4 的账号在故障实例上有 1 次在途调用，其他实例仍可使用剩余 3 个名额。租约到期后恢复全部 4 个名额。计费核对和并发回收互相独立

### 协调存储丢失或回档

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
