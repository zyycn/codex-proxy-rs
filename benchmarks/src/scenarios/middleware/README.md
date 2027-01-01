# 透传中间件端到端矩阵

按[快速开始](../../../README.md#快速开始)构建 `cpr-bench`，需要本机 Docker。以下命令在仓库根目录运行

```sh
"$bench" middleware
"$bench" middleware --cases baseline,one,five,ten --requests 500 --warmup 20 --concurrency 8
"$bench" middleware --cases large,sse100,timeout,reload --update-seconds 30
"$bench" middleware --cases baseline,trace-one,trace-ten --requests 1000 --warmup 30 --concurrency 4
```

每项使用独立 PostgreSQL、Redis、网关和回环上游。启动器创建一次性账号和 Key，通过管理接口上传本地包、核对默认实例并按需启用。请求驱动经 `POST /v1/responses` 访问网关，沿用[协议、重放及账本校验](../README.md)。可用 `--gateway-bin` 指定兼容的本机网关

[测试程序](main.rs)使用仓内 SDK 和 CLI 构建当前平台的 release 包。按[完整信任](../../../../docs/plugins.md#完整信任)在临时宿主运行，程序拥有与宿主相同的系统权限。只使用基准自带代码，不接受 `--plugin`。各层用相同程序、不同插件 ID 和显式顺序，按场景绑定 HTTP 或模型请求阶段，正常请求只调用一次 `next`，不读取正文、不改写报文

## 负载与判定

[默认方案](../../../profiles/middleware.toml)每项预热 5 次、测量 100 次、并发 4。可用 `--config` 替换定量 HTTP 方案，命令行参数优先。特殊项按下表调整

| `--cases` | 负载及额外检查 |
| --- | --- |
| `baseline` | 无插件，处理器调用数为零 |
| `disabled` | 安装后保留缺采样目录的默认停用实例，调用数为零 |
| `unmatched` | 启用一层，仅匹配 `/unused`，调用数为零 |
| `one,five,ten` | 1、5、10 层，实测调用总数等于发包数乘层数 |
| `trace-one,trace-ten` | 1 或 10 层模型请求透传，声明 `omitBodyAt: ["request"]`，覆盖请求内的调用、决定、流终态和最终快照。校验处理器调用总数 |
| `large` | 一层，`input` 文本恰为 8 MiB，回环端核对长度、填充及请求标识。最多预热 1 次、测量 16 次、并发 4 |
| `sse100` | 一层，不预热，100 客户端各发一次，首正文分片至少延迟 1 秒。校验逐帧顺序、内容和终态，上游同时在途峰值必须达到 100 |
| `timeout` | 一层，不预热。处理器挂起，HTTP 预算 100 ms。只有收到 502 和 `middleware_error` 才计成功。核对挂起处理器全部析构、上游及账本零请求 |
| `reload` | 一层，持续发包 10 秒，可用 `--update-seconds` 修改。上游首字节至少延迟 25 ms。开始调用后每隔 200 ms 用当前 revision 发布新配置并回读，发包期间至少确认两次更新，结束后旧版本须排空 |

## 报告

`report.md` 汇总吞吐、延迟、首帧、管道字节、网关 RSS 及回收。按 `report.json` 的 `request.results[].dataset` 定位矩阵项，`settings` 和 `fixture` 记录实际驱动与上游参数。每项分别保留 `warmups`、`resources`、`upstream`、`totals` 和 `problems`，账本含预热

- `totals.trace_bytes` 是排空后每条有诊断快照记录的平均 Zstd 数据字节数（含预热），无快照时为空。按全部请求摊销的列占用见 `totals.storage_bytes.trace_per_request`
- `middleware.calls/completed/cancelled` 来自 SDK 处理器入口、正常返回和返回前析构。超时项的延迟是客户端收到预期错误的耗时
- `received_bytes/sent_bytes` 从 SDK 侧统计实际 stdin/stdout 字节。每会话每 20 ms 输出计数快照，结束时补写。按预热后差值汇总，更新时包含新会话握手。采样有额外开销
- `updates` 为负载期确认的配置发布次数。`drain_ms` 从驱动返回起算，包含查询开销，最多等待 5 秒核对旧版本及当前会话调用、回调和流归零。单次取消确认耗时见 [stdio](../stdio/README.md)
- `resources.peak_rss_kib` 是网关峰值，`peak_plugin_rss_kib` 是同一采样点所有网关直接子进程的 RSS 之和的峰值。矩阵中只有插件是网关的直接子进程。通过 `pgrep` 和 `ps` 在起止及负载期间约每 250 ms 采样。缺少工具时留空，短窗口可能漏掉峰值，共享页会重复计入
- `middleware.handler_allocations_per_request` 和 `handler_allocated_bytes_per_request` 是每个请求所有插件处理器在轮询期间的分配次数与累计字节数。使用与 [Core](../../../benches/core/README.md) 相同的分配计数器，不含挂起期间的其他任务、管道驱动及网关分配。网关侧可单独运行 Core 分配基准
- `sse100` 先以同一发包方案运行无插件对照，也要求达到 100 路在途峰值。`first_token_delta_p95_ms` 为一层插件的首 Token P95 减去对照 P95。两轮独立采样，差值可能为负，比较性能应在空闲机器上重复测量

## 验证

默认[工具测试](../../../README.md#验证工具本身)覆盖大输入及错误判定。显式运行以下测试会构建程序并启动隔离服务

```sh
cargo +1.99.1 test --manifest-path benchmarks/Cargo.toml --locked --test main \
  -- --ignored --exact runner::middleware_matrix_checks_real_gateway_calls_and_reclamation
```
