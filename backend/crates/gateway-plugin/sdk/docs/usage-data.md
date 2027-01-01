# 用量查询、维护与计价

[返回 SDK](../README.md) · [公开服务](capabilities.md#公开服务)

用 `let usage = call.host.usage();` 查询和维护用量。单次操作调用[公开服务](capabilities.md#公开服务)，复用 `call::services::usage` 中的输入输出类型。完整扫描和分组统计通过受管回调分批读取。两者均绑定父调用

## 基础操作

| `host.usage()` 方法 | SDK 操作 | 服务名 | 输入与结果 |
| --- | --- | --- | --- |
| `get_record` | `GetRecord` | `usage.records.get` | 按 `id` 读取请求明细，包含费用快照与 Provider 观测 |
| `list_records` | `ListRecords` | `usage.records.list` | 按时间、查询范围、Provider、平台操作、模型、账号、Key 筛选，返回明细与下一页游标 |
| `write_records` | [`WriteRecords`](#明细维护) | `usage.records.write` | 批量 `put`、`update`、`delete`，返回实际变更的 ID |
| `list_aggregates` | `ListAggregates` | `usage.aggregates.list` | 分页读取调用方维护的聚合贡献，支持同样的时间与维度筛选 |
| `write_aggregates` | [`WriteAggregates`](#聚合维护) | `usage.aggregates.write` | 按聚合键批量覆盖或删除统计贡献 |
| `evaluate_pricing` | [`EvaluatePricing`](#费用试算与写回) | `pricing.evaluate` | 根据当前价目或指定价格试算，逐项返回 `estimated` 或 `not_estimable` |

请求列表只含明细。全局与分组统计包含聚合贡献，趋势由[统计查询](#完整扫描与分组统计)提供。统计中的原生请求指来自请求明细的记录，包含内置平台和插件平台。批量写入前先核对[限制与重试规则](#批量错误与重试)

## 查询范围与平台身份

`GetUsageRecord.scope` 和 `UsageRecordFilter.scope` 都是 `Option<ProviderScope>`。列表与聚合查询传入 `filter`，扫描与统计传入 `filter.records`。省略或填 `None` 时，声明 `provider` 能力的插件默认查询当前实例，其他插件默认查询全部。插件可以显式选择下列任一范围

| Rust | JSON | 纳入范围 |
| --- | --- | --- |
| `ProviderScope::Builtin` | `"builtin"` | 仅明确归属 `openai`、`xai`、`antigravity` 的明细和聚合贡献 |
| `ProviderScope::PluginInstance(id)` | `{"plugin_instance":"实例 UUID"}` | 请求时归属该实例的记录 |
| `ProviderScope::Provider(id)` | `{"provider":"p-video"}` | 指定平台的记录 |
| `ProviderScope::All` | `"all"` | 所有平台和未选定平台的记录 |

`Some(ProviderScope::default())` 显式选择 `Builtin`。查询使用请求时保存的身份，停用、升级或卸载实例不改变历史归属。已标记为插件来源的记录不能进入内置范围。导入明细和外部聚合缺少执行身份，按明确的平台 ID 区分，不能用实例 ID 匹配

要包含选定平台前的网关拒绝、未知平台或未指定平台的贡献，使用 `All`。知道平台 ID 时也可用 `Provider(id)` 精确筛选

`provider` 与 `provider_operation` 分别按平台 ID 和实际操作名精确筛选。操作名长度为 1～128 字节，不能含控制字符。多个条件取交集，在分页和统计前应用。`get_record` 查询范围外的 ID 返回 `not_found`，跨实例取回明细时要沿用列表的 `scope`

`UsageRecord` 和 `UsageRecordFact` 顶层返回三个可选字段，历史记录缺失时为 `null`

| 字段 | 说明 |
| --- | --- |
| `provider_origin` | `builtin` 或 `plugin`，未选定平台时可为空 |
| `provider_instance_id` | 执行请求的插件实例 ID |
| `provider_operation` | 平台实际操作，例如 `generate` 或 `video.create`。`data.operation` 保留网关记录的操作类别 |

列表和单条明细还提供可选的 `client_status_code`、`upstream_status_code`，分别表示客户端和上游 HTTP 状态。请求结果见 `data.outcome`。插件上报的业务对象通过 `provider_observation` 读取，详情见[独立 Provider](providers.md)

## 完整扫描与分组统计

启用 `io` 后，以下方法返回 `UsageReader`。用 `next_batch()` 逐批读取

| 方法 | 回调 |
| --- | --- |
| `host.usage().scan_records(ScanUsageRecords)` | `host.usage.records.scan` |
| `host.usage().query_statistics(QueryUsageStatistics)` | `host.usage.statistics.query` |

SDK 用 `host.usage.read.next` 拉取、`host.usage.read.close` 关闭。四种回调均用空控制参数和二进制 JSON

```rust,no_run
use gateway_plugin_sdk::{PluginFault, client::HostClient};
use gateway_plugin_sdk::call::services::usage::{
    ProviderScope, QueryUsageStatistics, UsageGrouping, UsageReadBatch,
    UsageReadFilter, UsageRecordFilter,
};

async fn read_statistics(
    host: &HostClient,
    start_ms: i64,
    end_ms: i64,
    scope: Option<ProviderScope>,
    mut consume: impl FnMut(UsageReadBatch),
) -> Result<(), PluginFault> {
    let mut reader = host.usage().query_statistics(QueryUsageStatistics {
        filter: UsageReadFilter {
            records: UsageRecordFilter {
                start_ms,
                end_ms,
                scope,
                provider: None,
                provider_operation: None,
                model: None,
                account_ref: None,
                client_key_ref: None,
            },
            routing_group_ref: None,
        },
        group_by: UsageGrouping::ProviderOperation,
        batch_size: None,
    }).await?;
    while let Some(batch) = reader.next_batch().await? {
        consume(batch);
    }
    Ok(())
}
```

### 范围与明细

- 时间按请求开始时间落入 UTC 毫秒 `[start_ms, end_ms)`，外部贡献按自身归属时间纳入
- 筛选支持 Provider、上游模型、账号、稳定 Client Key ID 及请求时保存的路由分组 ID。模型筛选与分组均使用实际 `model`，请求侧名称单独保存在 `requested_model`
- 明细按 `(started_at_ms, id)` 升序，包含 `UsageRecordData`、User-Agent、推理强度、Subagent kind、请求类型、已保存的路由范围与分组、恢复标记及统计资格
- `request_counted` 表示请求计数资格，`usage_counted` 表示完整交付用量资格，沿用宿主的预热和恢复关联规则
- 原始 Provider 观测与计价明细通过 `GetRecord` 获取，扫描只交付窄事实

### 分组与覆盖

`UsageGrouping` 支持 `model`、`key`、`key_model`、`routing_group`、`provider_operation`。首行 `group = null` 为本次查询范围内的总计，其余为全部分组。`observation.total_groups` 不含总计

- **路由**　按 `routing_group_refs` 分组，空列表归未关联。筛选先匹配请求，再计入所属各组，全局只计一次
- **操作**　读取 `group.provider_operation`。不同平台的同名操作会合并，需要单个平台或实例的数据时传入对应的 `scope`。外部贡献不带平台操作或实例身份，按操作分组时单列，按操作或实例筛选时排除
- **缺维度**　原生缺失身份为 `null`。外部贡献单列 `unassigned_contribution = true` 并计入总计。显式筛选只匹配已提供的维度，按路由分组筛选排除外部贡献
- **越界**　合并有符号贡献后任一组计数或金额越界，读取失败，整份结果不完整

| 字段 | 口径 |
| --- | --- |
| `values` | 必含请求计数。Token 缺失为未知，零为 `"0"` |
| `native_request_count`、`native_token_samples` | 原生请求数、各 Token 指标已知的请求数 |
| `contribution_count`、`contribution_token_samples` | 外部贡献记录数、各指标已知的记录数。请求覆盖率按来源解释 |
| `costs`、`cost_coverage` | 原币种总额及内外分项。覆盖按原生完整交付请求分 Provider 上报、宿主计算和不可用三类计数 |

### 快照、期限与关闭

- **快照**　`generated_at_ms` 锚定只读快照。统计返回已发布投影的覆盖、状态、滞后秒数和代次。后续变化待 Worker 投影
- **分批**　默认且最多 1024 行，`UsageReadBatch` 编码上限 2 MiB。单行超限返回 `capacity_exceeded`。仅 `complete = true` 表示完整，之后 SDK 返回 `None`
- **期限**　排队、SQL 及批间等待共用总期限。超时、取消、超限或存储失败使结果不完整
- **关闭**　单消费者。取消一次等待后 `next_batch()` 续读原批次，提前退出用 `reader.close().await`。句柄绑定实例与父调用，父调用结束或取消即回收
- **停用**　普通停用只阻止新调用，显式排空取消在途调用。插件管理重试、进度与重查检查点

## 明细维护

仅操作已结束的请求。`put` 与 `update` 清除原计价明细快照，后续按写入值读取。影响历史统计，不重新结算或修改 Key 预算账本

来源、实例和平台操作由宿主记录，写入体 `UsageRecordData` 不包含这些字段。已有 `provider_origin` 的记录禁止用 `put` 更换 `data.provider`，更换时整批返回 `invalid_input`

| 操作 | 行为 |
| --- | --- |
| `put` | 以稳定 `id` 新建或覆盖合同内明细字段 |
| `update` | 按 ID 整组替换 Token 或费用，省略部分不变，目标缺失返回 `not_found` |
| `delete` | 目标不存在仍成功，不计入 `changed_ids` |

`UsageTokens` 输入含缓存，输出含推理。`null` 未知，`"0"` 已知为零。调用方负责口径转换，宿主不核业务关系。费用用 `known { source, amount, currency }`（含零），清空用 `unavailable`

## 聚合维护

`UsageAggregateKey` = `bucket_start_ms` + `dimensions` + 调用方 `key`。`put` 按完整键覆盖，不累加。移动须写新键、删旧键

- `dimensions` 可含 Provider、模型、账号、Key、操作和传输类型。`counts` 按 `UsageMetric` 统计请求、终态、完成次数和 Token。`costs` 按币种存十进制金额。计数与费用均可负数冲正
- 按 `bucket_start_ms` 计入总量、趋势、维度统计和账号用量。日汇总不拆到小时。见[分组与覆盖](#分组与覆盖)
- 按请求或响应 ID、状态码、结果或文字筛选时排除贡献。贡献不产生延迟样本、尝试次数或明细页数
- 重建保留贡献，由写入方清理。历史保留策略仅清明细

## 费用试算与写回

`EvaluatePricing` 按上游模型、Token、服务档位及当前或指定价格逐请求试算，不写记录。每项返回 `estimated` 或 `not_estimable`，缺 Provider、必要用量或价格时不可估算

| Provider | 所需 Token |
| --- | --- |
| OpenAI、xAI 文本 | 输入、输出、缓存读写。图像输入及输出均须明确为 `"0"` |
| Antigravity | 输入与输出。有图像价带须给图像输出，图文输入异价须给图像输入且缓存能按模态唯一拆分 |

冻结计划未挂 `service` 时，`request` 中试算不阻止换号重试。要在交付流式前导后保留重试资格，只能挂 `request` 且须原样透传未读正文

按明细逐条试算，用 `WriteRecords::Update` 写回。补缺只选 `unavailable`，全量覆盖自行限定范围。日汇总可能无法复现长上下文档位与逐请求舍入，结果仅含可从 Token 推算的费用

## 批量、错误与重试

- 每次写入或试算接受 1～500 项，编码后的输入不超过 2 MiB
- `ListRecords`、`ListAggregates` 每页默认 100 条，最多 200 条，明细页累计内容超过 2 MiB 时需减小页大小
- 时间为 UTC 毫秒，查询范围为左闭右开；游标不透明，仅用于相同筛选条件的后续页，分页不冻结跨调用快照
- `UsageCount`、`UsageDelta` 使用十进制字符串，避免 JavaScript 丢失整数精度；持久化数值受 PostgreSQL bigint 与费用精度范围限制
- 单次写入按输入顺序在一个事务中执行，任一项失败则整批回滚；跨批次进度由调用方保存
- 存储操作共享宿主观测连接与执行预算，超时、锁等待或取消会结束该次执行并释放资源
- 错误类型包括 `invalid_input`、`not_found`、`conflict`、`capacity_exceeded`、`unavailable`，分批读取还区分 `cancelled` 与 `timeout`

响应丢失时，按稳定 ID 或聚合键查询后重试覆盖。调用方负责来源映射、去重、并发写入、进度、调整记录和恢复。宿主按当前调用身份记录变更审计，不提供幂等回执
