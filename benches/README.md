# 网关性能回归基准

`benches/` 是独立的 Rust 工作区，使用自己的 [Cargo.toml](Cargo.toml) 和 [Cargo.lock](Cargo.lock)。**只有显式运行基准命令才会发起测量。** 后端构建、测试、Clippy 和发行镜像均不需要这个目录。

先用 `quick` 验证环境、协议与账本，再按变动选择测量范围。只测插件管道可直接运行 [stdio](src/scenarios/stdio/README.md)，无需 Docker。比较请求性能时，使用同一个驱动交替运行两个版本。

## 快速开始

在仓库根目录运行。需要 Rust 1.99.1、rustup、Git 和本机 Docker。使用本地 Linux 或 macOS 环境，跨版本对照还需 `tar`。首次构建和拉取镜像需要联网。请只运行可信任的本地提交、程序及插件。

```sh
cargo +1.99.1 build --manifest-path benches/Cargo.toml --locked --release
bench=benches/target/release/cpr-bench
"$bench" quick
```

命令输出报告目录。默认位置为 `benches/target/reports/<随机 ID>`。也可用 `--output` 指定尚不存在的目录。先看 `report.md` 中的正确性结论和分位数，再用 `report.json` 核对配置、各轮样本和失败原因。构建、启动或参数错误可能发生在生成报告前。

## 分层与职责

| 入口 | 执行范围 | 适合回答的问题 |
| --- | --- | --- |
| [core](core/README.md) | Cargo bench 目标。内存端口、真实快照与调度，计时和分配采样分开，另提供 Criterion 模式 | 账号或目录增大后，鉴权、选路、计价和完整 Core 执行哪一步变慢 |
| [database](src/scenarios/database/README.md) | Cargo bench 目标。独立 PostgreSQL、真实 Store 调用，造数、迁移和准备投影在计时外完成 | 混合平台下，分页、时间桶边界、结算、投影和清理的耗时或 SQL 工作量是否增加 |
| [stdio](src/scenarios/stdio/README.md) | 单会话 Runtime 和 SDK 子进程，使用默认真实管道、写入预算和流控 | 大正文是否拖慢小请求或取消确认，省略正文能减少多少传输 |
| [middleware](src/scenarios/middleware/README.md) | 隔离网关、内置回环账号和基准自带的 SDK 透传进程 | 安装、匹配、层数、大输入、100 路 SSE、超时和持续更新各带来多少开销 |
| [request](src/scenarios/README.md) | 独立驱动通过回环网络访问真实网关，独立上游按计划返回可验证事件，按需安装示例插件 | HTTP、SSE、WebSocket 和插件调用的吞吐、首帧和尾延迟如何变化 |
| `soak` | 复用请求驱动和校验，按持续时间发起混合负载，周期采样网关进程 | 负载持续后 RSS 和文件描述符是否继续增长，排空后是否残留请求或租约 |
| `compare` | 同一驱动、相同参数，分别构建两个版本的网关，逐轮交换运行顺序 | 相同请求下的变化能否在多轮中复现 |

网关运行时不依赖基准包。三个 bench 目标和中间件测试程序通过开发依赖使用后端 crate。请求驱动、上游和网关是独立进程。启动器通过公开管理 API 创建测试资源，网关排空后用只读汇总 SQL 对账。请求计时不包含编译、拉起容器、配置账号、预热和关停。

## 目录与依赖方向

```text
benches/
├── profiles/               TOML 默认方案，控制样本量、并发和数据规模
├── core/                   Core 微基准，共用快速采样和 Criterion 场景
├── src/
│   ├── runner/             解析方案、构建版本、编排预热与测量
│   ├── environment/        创建临时服务、配置账号、关停和对账
│   ├── upstream/           回环上游，生成响应并记录实收请求
│   ├── driver/             发包速率、并发、连接复用与超时
│   ├── scenarios/          请求行为和校验
│   │   ├── http.rs         非流式生成与管理查询
│   │   ├── sse.rs          流事件和首个正文分片
│   │   ├── websocket.rs    握手与多轮会话
│   │   ├── provider.rs     插件回显、任务创建与下载
│   │   ├── stability.rs    混合负载、取消、断连与重放核验
│   │   ├── middleware/     自带 HTTP 与模型请求中间件及管道计数
│   │   ├── stdio/          独立 Cargo bench 目标，测量插件管道
│   │   └── database/       独立 Cargo bench 目标，调用 Store
│   ├── datasets/database/  可重复造数的 SQL
│   ├── metrics/            请求分位数和网关进程资源采样
│   └── reports/            版本比较、JSON 和 Markdown 报告
└── tests/                  工作区边界、命令行与回环协议检查
```

[启动器](src/runner/mod.rs)读取方案并分配环境。[驱动](src/driver/mod.rs)按计划发包，调用[场景](src/scenarios/mod.rs)完成协议校验。[上游](src/upstream/mod.rs)单独记录实收流量。驱动核对两端计数，启动器在网关排空后对账，最后由[报告模块](src/reports/mod.rs)汇总。更改负载参数从 `profiles/` 入手，新增协议行为放在对应场景。

Core、数据库和插件管道基准各有独立入口。中间件测试程序作为 example 单独构建，使用仓内 SDK。Cargo 仅使用当前工作区根清单的依赖补丁，更新后端 SQLx 补丁时需同步基准清单和锁文件。[边界测试](tests/architecture.rs)核对工作区、依赖方向和补丁版本。

## 选择负载

```sh
"$bench" core --size medium --iterations 100
"$bench" stdio --iterations 10 --concurrency 4
"$bench" middleware --cases baseline,disabled,unmatched,one,five,ten
"$bench" middleware --cases large,sse100,timeout,reload --update-seconds 10
"$bench" database --rows 100000 --dataset both --iterations 10
"$bench" request --scenarios http,sse --concurrency 10 --requests 1000
"$bench" request --scenarios retry --concurrency 4 --requests 100
"$bench" request --scenarios ws --concurrency 4 --rps 50 --duration 1m
"$bench" soak --duration 10m
"$bench" compare --base main --head WORKTREE --rounds 3 --scenarios http,sse,ws
```

- `quick` 采用 [小规模方案](profiles/quick.toml)，Core 和 Store 各采样 5 次，普通请求场景预热 2 次、测量 16 次，任务创建跳过预热。只用来验证能否正常运行。
- 命令自带 [Core](profiles/core.toml)、[数据库](profiles/database.toml)、[插件管道](profiles/stdio.toml)、[中间件](profiles/middleware.toml)、[请求](profiles/request.toml)和[持续运行](profiles/soak.toml)方案。用 `--config <路径>` 提供完整 TOML 替换对应方案，命令行参数最后生效。TOML 的 `duration` 单位为秒，命令行还接受 `30s`、`10m`、`6h`。修改内置文件后重新构建工具。
- `--requests` 和 `--duration` 二选一，每个场景独立计算。默认各并发客户端等待响应后发下一次。指定 `--rps` 后按计划时间发起，驱动单独记录调度等待和漏发。先用并发 1 确认结果，再按机器能力递增。
- 除单独运行的双账号 `retry` 外，同一轮共用一个内置账号。含 `ws` 或 `mixed` 时整轮使用 WebSocket 上游，其余默认使用 HTTP 上游。要固定协议，可在 TOML 中设 `websocket_upstream`。测量 HTTP 上游时单独运行 `http,sse`，跨版本保持一致。
- `request`、`quick`、`soak`、`middleware` 可用 `--gateway-bin <可执行文件>` 指定本机网关。报告将其标为 `external`，自行保存对应版本和构建参数。

### 换号重试

单独运行 `request --scenarios retry`。启动器创建两个 HTTP 账号。上游第一次返回明确的过载错误和超出等待上限的建议，第二次必须通过另一个账号成功。同号重试、额外尝试、漏记请求或重复结算都会使检查失败。该场景不注入取消或断连。

### 透传中间件

运行 `"$bench" middleware` 测量[完整矩阵](src/scenarios/middleware/README.md)。无需外部插件或真实账号，沿用隔离请求层、上游校验及账本核对。该命令分别报告每个矩阵项的网关资源和 SDK 双向传输量

### 插件与混合请求

运行 `plugin-*` 场景需自备兼容[请求场景](src/scenarios/README.md#场景与请求单位)的 Provider 安装包。当前 `modules/plugins/examples/` 未提供此包。插件会作为本机程序执行，只使用可信且匹配当前平台的包。

[启动器](src/environment/admin.rs)设置 `provider_id=p-bench`、指向回环上游的 `base_url` 和 `transport=http`，再通过插件管理接口 `api/accounts/create`、`api/overview` 和 `api/groups/change` 创建账号、读取版本并分组。

```sh
"$bench" request --plugin "$PACKAGE" --scenarios plugin-generate,plugin-http,plugin-sse,plugin-ws,plugin-job --requests 16 --concurrency 2
"$bench" soak --plugin "$PACKAGE" --duration 1h
```

使用默认定量方案并传入插件包时，工具追加这五项。自定义方案或显式选择场景时按所选列表执行。一次 `plugin-job` 包括创建并下载，验证交付任务 ID 后能找到绑定。示例实例最多保存 64 个任务，启动器跳过任务预热并将该项限制为 64 次。

有插件的 `mixed` 每 20 次安排 8 次 SSE、4 次 HTTP、3 次 WebSocket、2 次插件生成、2 次插件 HTTP 回显及 1 次管理查询。无插件时每 15 次为 8、4、3 次内置请求。持续运行默认注入各 1% 的取消和断连。可用 `--cancel-rate 0 --disconnect-rate 0` 关闭。该场景不自动变更生产配置、停用账号或更新插件。

## 报告与判定

`revision` 记录基准工具所在源码的 Git 版本。Core、数据库、插件管道和中间件测量另记 `backend_revision`，请求层记录 `gateway`，版本对照记录 `comparison.base` 和 `comparison.head`。各目录有未提交变化时，对应版本附加 `+dirty`。正式对照请使用可复现的提交。

1. **先看正确性**。响应校验失败、漏发、上游重放、传输不符或收尾异常会以非零状态退出。检查 `warmups`、`results` 中的 `errors`、`problems`，以及 `totals` 下的运行中请求、请求租约、逐笔账本差异。账本含预热，任务下载、管理查询和 WebSocket 连接的计数单位与驱动操作数有区别。
2. **再看性能**。`compare` 用本地 Git 提交或显式的 `WORKTREE`，默认目标为 `HEAD`。用 `git archive` 取出提交的后端与版本文件，各自构建，保留当前分支和工作树。每次运行使用新环境，按 A/B、B/A 交替。每个指标先取各轮中位数，再计算相对变化。对照限于请求层，Core 和 SQL 需分别固定版本、规模与参数运行。
3. **复测变化**。吞吐下降 5% / 10%、P50、P95 或首帧 P95 增长 5% / 15%、P99 增长 10% / 20% 分别提示建议复测和重点复测。阈值只作提示。缺少首帧样本时跳过该项。需固定机器、构建参数、数据、上游传输与延迟，避开其他编译或负载。少量样本不能说明尾延迟稳定。
4. **检查资源**。请求层在起止及运行期间约每 5 秒采样网关 RSS 与文件描述符。需要 `ps`，Linux 读 `/proc`，macOS 使用 `lsof`。缺失值为空。报告反映采样峰值，需结合时间序列和多轮排空结果判断增长原因。

排空后按请求 ID 核对每笔金额，同时由驱动计算 `expected_min` 和 `expected_max`，防止只比两张表而遗漏两边都缺少的记录。管理查询不计费，示例任务一次操作含两笔请求，示例 WebSocket 每个连接对应一笔。主动中止可能发生在准入前或准入后，此时只能校验记录数范围。两边金额同时出错仍需用已知报价的计费回归测试发现。

### 请求记录占用

网关排空后从隔离库读取 `totals.storage_bytes`，含预热。中间件矩阵每项独立建库，分别统计。

- `model_requests` 是整张请求表的分配字节数，已含主表索引 `indexes` 和大字段表及其索引 `toast`。尝试事件 `ops_events` 和费用账本 `charge_events` 单列
- `totals.trace_bytes` 只统计有快照的请求，当前为 Zstd 数据长度，对照旧提交时为 JSONB 文本长度。跨存储格式比较请使用 `storage_bytes.trace_per_request` 和整表占用
- `*_per_request` 按全部请求取各列 `pg_column_size` 的平均值，空值按零计。覆盖诊断、请求观测、上游观测和计费快照。列大小已反映数据库压缩，与整表占用有重叠
- 用 `model_requests / totals.requests` 估算同类请求的平均空间。空库固定开销、页内空闲和更新产生的旧行会影响结果。比较时固定请求量和场景，不计 WAL、日志和备份

## 隔离与清理

统一入口仅在本机启动临时服务，PostgreSQL 使用 `postgres:18-bookworm`，Redis 使用 `redis:8-alpine`。端口绑定回环，凭据每轮生成。数据库基准由启动器提供控制库地址，独立执行 Cargo 目标时才需要按[数据库说明](src/scenarios/database/README.md)手工指定专用实例。不要使用生产凭据或业务库。

正常结束和 Ctrl+C 路径释放本轮临时资源。进程被强制终止或 Docker 不可用时检查遗留服务，仅清理本轮容器与临时文件。报告目录和 Cargo 构建缓存保留。

## 验证工具本身

以下命令在仓库根目录运行。默认集成测试会启动本机回环进程，无需 Docker 或网关账号。完整中间件矩阵需[显式运行](src/scenarios/middleware/README.md#验证)。

```sh
cargo +1.99.1 fmt --manifest-path benches/Cargo.toml -p cpr-bench -- --check
cargo +1.99.1 clippy --manifest-path benches/Cargo.toml --locked --workspace --all-targets --all-features -- -D warnings
cargo +1.99.1 test --manifest-path benches/Cargo.toml --locked --test main
```
