# 请求场景与独立驱动

日常运行使用 [基准入口](../../README.md) 的 `request` 或 `soak`，分别使用 [request.toml](../../profiles/request.toml) 和 [soak.toml](../../profiles/soak.toml)。以下子命令适合独立检查发包、上游与网关之间的行为。

入口按整次运行的场景选择内置账号传输。只跑 HTTP 和 SSE 时默认使用 HTTP 上游，也可在场景 TOML 中设置 `websocket_upstream = true`。包含 `ws` 或 `mixed` 时入口使用 `prefer_websocket`，同批 HTTP 和 SSE 也会经 WebSocket 上游，显式设为 `false` 会报错。独立驱动不会修改账号配置，手动装配时请为 WebSocket 场景使用支持对应传输的账号。

每个并发客户端在一批 HTTP 和 SSE 调用中复用同一个会话 ID，WebSocket 每次握手单独生成。请求标识仍按批次与请求序号区分。客户端只在读写 WebSocket 时响应心跳。发包前会轮换空闲已满 20 秒或连接时长已满 59 分钟的连接，避免混合负载长时间不读取心跳以及触及网关连接时限。发送后遇到读写错误直接计入失败。

## 独立运行

按[快速开始](../../README.md#快速开始)构建工具并设置 `bench` 后，在本机启动可控上游，保留该进程。首行 JSON 的 `url` 是动态分配的回环根地址。

```sh
"$bench" upstream --port 0 --first-token-ms 20 --chunk-ms 5
```

将临时网关的 API Key 账号上游地址设为该根地址加 `/v1`，配置对应模型和传输方式。下面的 `GATEWAY` 和 `UPSTREAM` 都是形如 `http://127.0.0.1:端口` 的根地址。由启动器将隔离网关的临时 Client Key 通过环境变量 `CPR_BENCH_KEY` 传给驱动。驱动禁用 HTTP 代理与自动跳转。不要传入线上凭据。

```sh
"$bench" request-driver --gateway "$GATEWAY" --upstream "$UPSTREAM" \
    --scenario sse --requests 100 --concurrency 4 --expect-transport http

"$bench" request-driver --gateway "$GATEWAY" --upstream "$UPSTREAM" \
    --scenario mixed --duration 60 --rps 100 --concurrency 10 \
    --cancel-rate 0.01 --disconnect-rate 0.01 --seed 1
```

每次运行会向上游 `POST /benchmark/start` 开启独立批次，结束时读取 `GET /benchmark/stats`。同一个上游实例请串行运行不同批次。直连检查时可把两个地址都设为上游根地址，仅适用于内置协议自检，结果不能用于评价网关性能。

## 场景与请求单位

| `--scenario` | 一次请求及校验 |
| --- | --- |
| `http` | 非流式 `POST /v1/responses`，核对 HTTP 状态、类型、响应和消息 ID、模型、正文与用量 |
| `retry` | 通过两个账号完成一次 HTTP 请求。上游将首个账号的请求以 503 拒绝，核对另一个账号接手、两次尝试和一笔结算 |
| `sse` | 同一入口的流式响应，逐帧核对事件顺序、分片大小和内容、终态与用量 |
| `ws` | 在 `/v1/responses` 发一次 `response.create`，校验整轮事件。每个客户端复用自己的连接，取消或断开后重新建连 |
| `plugin-generate` | 以 `p-bench/chat` 走标准 Responses 入口，样例插件将请求送到上游 `/generate`，核对 `chat-v2` 的生成结果 |
| `plugin-http` | 向样例插件 `/echo` 分段上传二进制，核对 202、平台标识、类型与完整回显 |
| `plugin-sse` | 向 `/echo` 分段上传 SSE，核对原始事件字节 |
| `plugin-ws` | 在样例插件 `/ws` 交替回显文本帧和二进制帧，每次往返为一次请求，另报连接数 |
| `plugin-job` | 创建任务并按返回的 ID 下载内容，核对任务状态、平台、大小与原始字节。每个样例实例最多保留 64 条，预热与正式批次合计须留足空间，显式指定 `--requests` |
| `mixed` | 默认每 15 次交错发送 8 次 SSE、4 次 HTTP、3 次 WS |

插件场景需要安装并授权[兼容的 Provider](../../README.md#插件与混合请求)。独立驱动 `request-driver` 的 `--provider` 默认为 `p-bench`。自定义入口均在 `/v1/sample/<provider>` 下。样例插件使用上游根地址，额度端点为 `/quota`。

使用 `mixed --with-plugin` 时，每 20 次依次穿插 8 次 SSE、4 次 HTTP、3 次 WS、2 次插件生成、2 次插件 HTTP 回显和 1 次只读管理查询。按发包序号分配，最后不足一轮时取前面的序号。管理查询为 `GET /api/admin/dashboard/summary`，仅携带 `CPR_BENCH_COOKIE` 的 `cpr_session`，由启动器单独提供临时管理员会话。管理流量单列为 `by_scenario.admin`，核对上游生成量和业务计费时均应排除。

## 负载与故障

- 默认 `--concurrency 4`，每个客户端完成一轮后立即发下一轮。指定 `--rps` 后按整个批次的固定速率安排发送，并发数限制同时在途的请求。等待空位与定时器延迟计入端到端耗时。
- `--requests` 默认为 100。改用 `--duration` 指定发包秒数，可用小数。窗口结束后等待在途请求完成。固定速率下，窗口内未能发出的请求记为 `dropped`，标记 `missed_schedule`。固定数量模式会继续发完计划数量。
- `--timeout-ms` 默认为 30000，从实际发起请求开始计时。`--cancel-rate` 和 `--disconnect-rate` 默认为 0，均为 0 到 1 的比例，合计不超过 1。`--seed` 默认为 1，用于按请求序号重复抽样。
- 计划取消在 `--cancel-ms`（默认 1）到达时丢弃尚未完成的请求。已完成的按实计数。计划断连在收到首个有效正文分片或首条 SSE 回显后立即断开，只用于 SSE、WS、插件生成和插件 SSE。混合场景中其他请求跳过断连。
- `--expect-transport http|ws` 检查上游实收传输，可与下游协议不同。含插件的混合场景只检查内置请求。驱动默认沿用上游模型，可用 `--model` 核对是否一致。

`retry` 请用统一入口单独运行。两个测试账号分别使用 `/a/v1` 和 `/b/v1`，上游按路径区分账号，无需记录认证信息。每个请求 ID 首次收到 `server_is_overloaded` 和 `Retry-After: 300`。仅第一次换号计入 `upstream.switches`，同号或后续重复仍计入 `upstream.replays`。成功的换号样本中，`upstream.errors` 与请求数相同。

## 上游选项

| 选项 | 默认值 | 行为 |
| --- | --- | --- |
| `--port` / `--model` | 0 / `gpt-5.4` | 仅监听 IPv4 回环，0 表示自动选端口。模型可通过 `GET /v1/models` 查看 |
| `--first-byte-ms` / `--first-token-ms` / `--chunk-ms` | 0 / 0 / 0 | 首帧数据前、首个正文分片前及后续分片之间分别等待的毫秒数 |
| `--bytes` / `--chunks` | 256 / 4 | 生成正文净字节数和分片数，最多 8 MiB 和 65536 片，每片至少 1 字节 |
| `--input-tokens` / `--output-tokens` | 16 / 8 | 模拟上游报告的输入、输出用量，独立于字节数 |
| `--status` | 200 | 对 HTTP 生成请求注入 4xx 或 5xx |
| `--interrupt-after` | 0 | 在流式响应的指定正文分片后切断，不发送终态。0 表示关闭 |

## 读取驱动结果

标准输出为一条 JSON。`requests` 为实际发起数，等于 `ok + failed + cancelled + disconnected`。`cancel_planned` 和 `disconnect_planned` 是抽样计划数。`elapsed_s` 包括窗口及在途收尾，不含上游批次管理。`rps` 为每秒成功次数，`attempts_per_s` 为每秒实际发起次数。

`p50_ms`、`p95_ms`、`p99_ms`、`first_frame_p95_ms` 和 `first_token_p95_ms` 只统计验证通过的可用样本，无样本为 `null`。首帧对应首个有效事件，首个 token 对应首个正文分片。`dispatch_wait_p95_ms` 统计所有实际发起请求的计划等待，`service_p95_ms` 单独统计成功请求自实际发出后的耗时。混合场景另按 `by_scenario` 查看各项分布。

`ws_connections` 为驱动成功握手数，`upstream.ws_connections` 为本批实际承载请求的上游连接数。`upstream.http` 和 `upstream.ws` 包含 `plugin_http`、`plugin_ws` 子集。取消可能在上游收到请求前发生，断开时上游也可能已经完成，因此上游中断数不必与客户端两类主动中止数相等。上游用 65536 个固定槽位检查重放，迟到超过一整圈且槽位已覆盖的请求计为 `invalid`。

出现响应校验失败、超时、漏发、传输不符、上游重放、计数不符或未收尾时，驱动保留结果，在 `problems` 中列出原因并以非零状态退出。查看 `errors` 中的分类计数可区分连接、协议与 HTTP 错误。
