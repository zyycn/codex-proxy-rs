# 单进程插件 stdio 基准

在仓库根目录运行，使用本机 Rust 1.99.1、Git 和 `ps`。无需 Docker、业务数据库、已安装的网关或外部插件。

```sh
cargo +1.99.1 run --manifest-path benchmarks/Cargo.toml --locked --release -- stdio --iterations 10 --concurrency 4
```

命令输出报告目录。先看 `report.md` 的分片协商结果、混合小请求 P99 倍率、三段等待、取消确认和流首帧，再查 `report.json` 的 `stdio.results`。使用 [默认配置](../../../profiles/stdio.toml) 时，轮数为 10，请求并发为 4。可用 `--config` 替换完整 TOML。轮数范围 1 到 1000，并发范围 2 到 16。想确认功能可以只跑一轮，尾延迟比较应增加样本量。

直接执行 Cargo 目标可获取单份 JSON。必须同时提供两个负载参数。无参构建、测试、`quick` 和未指定负载的 `cargo bench --bench stdio` 都不会启动这组测量。

```sh
cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked --bench stdio -- --iterations 10 --concurrency 4
```

### 对照 Call 分片大小

只有直接执行 Cargo 目标时可以追加 `--call-chunk-kib`。传 `0` 关闭分片，传 `16`、`64`、`128` 或 `256` 指定 KiB 上限。省略时和统一命令一样使用 Runtime 默认值。示例保持场景、正文大小、轮数和并发不变。

```sh
for kib in 0 16 64 128 256; do
    cargo +1.99.1 bench --manifest-path benchmarks/Cargo.toml --locked --bench stdio -- \
        --iterations 10 --concurrency 4 --call-chunk-kib "$kib"
done
```

握手后，基准先核对 `RpcSession::call_chunk_bytes()` 与本轮配置是否一致，不一致则退出并关停会话。直接输出的 `call_chunk_bytes` 或统一报告的 `stdio.call_chunk_bytes` 是实际协商上限，单位为字节，`0` 表示关闭。小请求可以单帧完成。字段缺失时协商结果未知。对照组只关闭正文分片，其他调度参数保持一致。

## 实际执行路径

[启动代码](session.rs)将当前基准程序封装成临时平台包，交给 Runtime 校验、解包并通过 `RpcSession` 拉起一个 [SDK 子进程](worker.rs)。同一会话使用默认 RPC 限制和 SDK 信用窗口。握手、临时包和关停不计时。基准进程与子进程各用两个 Tokio 工作线程。子进程只处理固定测试输入，关停后删除临时目录。

[测量代码](measure.rs)复用不可变的 `Bytes`，请求体在计时前准备。基础请求只回报接收长度，排除上游网络、模型推理、HTTP 接入和业务 JSON 解析。大并发下不同调用可共享同一块源正文，实际网关持有的独立请求体可能消耗更多内存。

| 场景 | 每轮负载与检查 |
|---|---|
| `small` | 100 次 1 KiB 请求。作为小请求 P99 基线 |
| `large` | 1、8、32 MiB 各执行并发数次。核对接收长度，记录吞吐和进程内存 |
| `mixed_small` | 每 10 次中固定 1 次 8 MiB、9 次 1 KiB，共 100 次。只统计 90 个小请求的延迟和每秒成功数，耗时包括整批大请求。大请求也必须全部成功 |
| `full_body`、`omitted_body` | 模型请求中间件各执行并发数次。分别发送 8 MiB 二进制正文和标明 `body_omitted` 的空载荷。SDK 解码 `RequestCall` 并调用真实 `host.middleware.next`，宿主回调检查原文保留且没有回传正文，返回固定空响应。测量从中间件请求头构造到 RPC 流结束，不覆盖挂载选择或 HTTP 中间件按需读体 |
| `cancel_ack` | 挂起一条响应流，同时发送 32 MiB 请求。SDK 读入约 1 MiB 后发出标记。宿主确认大请求仍未完成才取消挂起流，等待对端确认并验证大请求完成、响应流释放。每轮一次 |
| `streams` | 确认 100 个 SDK 流同时存活，再发送 32 MiB 请求。插件侧从有流订阅起累计读入 1 MiB 后，每流发 4 个 128 KiB 事件，触发信用补充。逐条校验长度、顺序标记与终态，检查 SDK 流对象归零并在原进程再发探针 |

## 指标解释

- `p50_ms`、`p95_ms`、`p99_ms` 按升序取最接近的上整排名。小样本的 P99 可能就是最大值。单次和混合组按设定并发连续发包，各先串行预热并发数次。取消和 100 路流式组单独逐轮执行。
- `p99_ratio` 是混合负载下小请求 P99 除以纯小请求 P99。建议在空闲机器上用相同编译配置、并发和轮数重复测量。不同场景按固定顺序运行，未排除机器负载或内存分配器预热的影响。
- [观测器](telemetry.rs)按逻辑 Call 计算 `bytes_per_op`，包括上下文、参数和二进制正文，不含帧头、元数据、续片的额外开销、回复、信用和回调。大正文的 `mib_per_s` 只用二进制正文计算。
- `plugin.rpc.outbound` 提供调用顺序锁等待 `order_wait_p99_us`、编码耗时 `encode_p95_us` 和写入额度等待 `budget_wait_p95_us`、`budget_wait_p99_us`。另从 `plugin.rpc.write_started` 计算入队到写泵开始首次写入的等待 `queue_p99_us`，不含完整管道传输。各阶段独立取分位数，不能相加推算请求 P99。
- 上述指标覆盖前七组请求负载。每个逻辑 Call 各计一次出站和首写，续片不重复计数。混合组按完整逻辑载荷分别排除 8 MiB 后台调用，只保留 1 KiB 小请求。两类样本数都必须与统计的请求数相符。观测器仅收集数值指标，忽略正文、调用标识和其他上下文。
- 大正文计时期间约每 20 ms 调用 `ps`，结束后补采一次。`memory.host_peak_rss_kib` 和 `memory.plugin_peak_rss_kib` 分别是两个进程的 RSS 采样最大值。采样可能漏掉瞬时峰值，读不到时为 `null`。结果包含预建正文、前序场景留存的内存和分配器缓存。若 RSS 随轮数上升，先固定并发、分档增加轮数，再结合流释放检查和同机纯管道对照，避免仅凭 RSS 判断泄漏。
- `cancel_ack` 延迟使用 Runtime 的 `plugin.rpc.cancellation_acknowledged.cancellation_us`，从取消入队至宿主收到 SDK 的 `Cancelled`，含写泵排队。`acknowledged` 必须等于轮数。缺少标记、确认超时或会话失效都会失败。
- `streams` 的 `first_frame_p50_ms`、`first_frame_p95_ms`、`first_frame_p99_ms` 从发起各流算到收到第一个完整事件，包含等待其他流就绪和大正文进入管道的时间。常规分位数算到收到流终态。`remaining_streams` 检查 SDK 侧本次响应流的释放情况，不代表进程所有资源都无泄漏。
