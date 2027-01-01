# PostgreSQL 基准

在仓库根目录运行。先将 `CPR_BENCH_DATABASE_URL` 设为本机专用 PostgreSQL 18 实例中已有控制库的连接地址。角色需有建库权限。URL 只接受 `127.0.0.1`、`[::1]` 或 `localhost`，不带查询参数或片段

```sh
cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked \
  --bench database -- 100000 both 5
```

三个参数依次为每个数据集的请求总数（1,000 至 10,000,000）、数据集（`builtin`、`mixed`、`both`）及每项的采样次数（1 至 100,000）。可按 10 万、100 万、1,000 万行分档。缺少位置参数或未设置专用 URL 时不会访问数据库。不要传入业务库地址

每个数据集单独创建 `cpr_bench_<随机标识>` 库，调用 Store 完整迁移，成功、场景报错或运行场景时按 Ctrl+C 都会尝试删库。强制终止或连接中断后，按标准错误中的库名在专用实例核实残留。大规模造数会同时占用明细、索引、统计投影及 WAL 空间

## 数据与场景

数据库入口在 [`benchmarks/src/scenarios/database/main.rs`](main.rs)。[数据准备](dataset.rs)按批次执行 [造数 SQL](../../datasets/database/)，[场景](scenarios.rs)调用 Store 并校验结果，[指标采集](metrics.rs)负责计时、统计差值和锁等待采样

两组数据都包含 10 个内置账号、4 个 Key、17 种模型和 1 个账号组。请求均匀分布在上一 UTC 日，按每两条使用同一 Key 和模型。每条为一次完整交付，10 个 Token，平台报价 0.01 USD

- `builtin` 全部来自内置平台
- `mixed` 另有 100 个插件账号，同组内内置与插件请求交替出现，内置数为总数的一半向上取整。只构造数据库事实，无需启动插件或真实上游
- `both` 依次执行上述两组。两组总行数相同，原生可见行数不同。比较版本时匹配数据集和行数

准备阶段分批写入明细，调用 `PgRequestAnalyticsRepository::maintain` 执行真实增量投影。队列收敛并执行 `ANALYZE` 后开始基准。读写均走 Store，业务池上限 2 个连接，观测预算 1 个名额。Dashboard 不接入 Redis 运行态

| 场景 | 每次调用及校验 |
| --- | --- |
| `requests_first`、`requests_deep`、`requests_model` | 每页 20 条，分别取首屏、中间页、精确模型首屏。核对总数、页码、数量及平台与模型范围 |
| `dashboard`、`key_usage`、`partial_buckets` | 核对全天概览、单 Key 汇总、首尾各裁去 7 分钟的请求数 |
| `accounts`、`account_groups` | 核对内置账号列表及分组成员数量 |
| `projection_100` | 所有读场景结束后追加待处理明细，每次维护 100 条，核对总事实数及插件归属 |
| `observation_write`、`key_settle` | 各写一次请求与首次尝试、结算一笔 0.01 USD。结束后重复结算同一请求，核对账本笔数、金额和关联请求 |
| `expired_bindings_100` | 仅混合数据集，每次删除 100 条过期任务绑定，验证有效绑定保留 |

## 读报告

标准错误输出进度。标准输出为一份 JSON，`results` 每条对应一个数据集的一个场景。每项先预热一次。迁移、造数、预热、统计快照和结果校验均在计时外。任意校验失败都会终止并返回非零退出码

| 指标 | 口径 |
| --- | --- |
| `samples_ms`、`p50_ms`、`p95_ms`、`p99_ms` | 逐次异步调用的墙钟耗时与最近秩分位数，含本机往返。少量样本的尾部分位数会与最大值重合 |
| `sql_exec_ms`、`wal_bytes_sql` | 当前临时库所有采样轮次的顶层 SQL 执行时间与 WAL 字节数增量。实例启动时预加载 `pg_stat_statements` 且以超级用户运行时启用，缺少统计时为 `null` |
| `seq_tuples`、`index_entries` | 用户表顺序扫描返回的活行数及索引扫描返回的条目数增量。两者不能相加解释为去重行数 |
| `buffer_hits`、`buffer_reads` | 用户表堆和索引的缓冲区命中与读取块数增量 |
| `wal_bytes_cluster` | PostgreSQL 实例的 WAL 插入位置差值，含同期其他活动 |
| `activity_polls`、`peak_busy_connections`、`lock_wait_samples` | 约每 10 毫秒采样一次，记录采样次数、非空闲业务连接峰值和锁等待连接样本总数。未采到时后两项为 `null`，短暂等待可能漏采 |

数据库累计量按场景取差值，比较时保持相同采样次数、服务配置与负载。统计含义见 PostgreSQL 18 的 [累计统计](https://www.postgresql.org/docs/18/monitoring-stats.html) 和 [pg_stat_statements](https://www.postgresql.org/docs/18/pgstatstatements.html)
