# Core 微基准

在仓库根目录运行。基准使用合成数据和进程内端口，不连接数据库、Redis、插件进程或上游服务。

```sh
cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked --bench core
cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked --bench core -- core/medium/account_selection
cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked --bench core -- --iterations 5 --size small
```

前两条命令分别用 Criterion 测量全部场景和指定场景。第三条命令使用快速模式，向标准输出写入一个 JSON 对象。两种模式运行同一组操作。

## 输入规模

| `--size` | 账号总数 | 模型总数 | 插件实例 | 参与内置平台调度的账号 |
|---|---:|---:|---:|---:|
| small | 10 | 20 | 2 | 8 |
| medium | 100 | 1,000 | 8 | 92 |
| large | 1,000 | 5,000 | 40 | 960 |
| extreme | 10,000 | 10,000 | 79 | 9,921 |

各档都使用一个合成客户端 Key。内置平台发布一个生成模型，其余模型分散到多个[独立平台实例](../../../backend/crates/gateway-plugin/sdk/docs/providers.md#注册平台)。每个实例使用独立的平台 ID、一个账号和最多 128 个模型。128 是基准选取的分片大小。每个模型都有平台限定名，运行设置中的别名指向最后一个实例的模型。

## 计量范围

| 场景 | 每次操作 |
|---|---|
| `key_authentication` | 构造 Bearer 认证请求，经执行服务校验并获取客户端策略 |
| `model_resolution` | 由快照注册表解析别名、绑定平台、读取模型能力 |
| `provider_routing` | 使用已认证作用域和生成请求构建内置平台候选计划 |
| `account_selection` | Smart 策略按在途数、近期请求、额度、失败率与首输出延迟等信号选号 |
| `account_wait_order` | 筛选可等待账号并按排队优先级排序 |
| `snapshot_read` | 通过发布句柄获取并释放当前快照引用 |
| `snapshot_rebuild` | 从内存复制配置事实，重建平台索引，调用快照编译器并释放结果。原始模型贡献复用同一份不可变目录 |
| `provider_quote` | 校验合成上报的美元金额，转换为 Core 费用估算 |
| `token_pricing` | 按固定费率计算输入、输出和缓存读取费用，生成明细并应用 1.25 倍自定义倍率 |
| `trace_disabled` | 禁用追踪的上下文上尝试记录 10 个调用 |
| `trace_calls` | 创建时间线并记录 10 个调用首结果 |
| `trace_decisions` | 每次调用再附加透传决定 |
| `trace_terminals` | 每次调用再附加流终态，合计 30 个阶段 |
| `trace_encode` | 仅将已准备的 10 个完整调用编码成有界终态快照 |
| `trace_snapshot` | 从创建时间线到 10 个完整调用的快照编码，真实插件与数据库成本见[中间件矩阵](../../src/scenarios/middleware/README.md) |
| `core_execution` | 克隆生成操作，完成鉴权、准入、路由、选号、事件流消费、下游提交、终态写入与费用结算 |

完整请求通过 `DefaultExecutionService` 执行。本地 Provider 报告用量和费用。内存端口直接授予准入，检查单次尝试成功、客户端状态码、费用和结算次数。外部存储耗时、真实协议编解码与厂商私有价目规则均不计入。

## 快速模式

`--iterations` 接受 1 至 100,000，表示每个场景预热后采集的样本数。JSON 中的 `results` 按场景列出以下字段。

- `scenario` 为上表的场景名。
- `p50_ms`、`p95_ms`、`p99_ms` 按样本排序并取向上取整的对应秩次，单位为毫秒。模型解析、快照读取、上报金额转换、Token 计价、禁用追踪分别按 32、128、256、64、32 次操作的批平均值采样，其余场景每次采样执行一次操作。
- `bytes_per_op` 和 `allocations_per_op` 由 `allocation-counter` 在计时后单独运行一批操作取得，分别表示当前线程累计分配字节数和分配次数除以批大小后的整数值。

少量迭代适合验证场景。5 次采样时 p95 和 p99 都是最高样本值。比较性能时请固定机器、编译配置和负载，使用 Criterion 采样。
