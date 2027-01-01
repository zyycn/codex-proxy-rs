//! 按原生主键维护已结束的请求明细，复用统计失效触发器

use super::super::{
    observability::optional_status,
    usage_facts::{push_provider_scope, push_record_filter, usage_data_scope},
};
use super::*;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, postgres::PgRow};
use std::collections::BTreeMap;

const SELECT: &str = "select id,client_api_key_ref,provider_kind,provider_account_ref,
    provider_origin,provider_instance_id::text as provider_instance_id,provider_operation,
    client_status_code,upstream_status_code,requested_model_id,upstream_model_id,
    request_observation_json #>> '{request,protocol}' as protocol,
    request_observation_json #>> '{request,endpoint}' as endpoint,
    operation,client_transport,service_tier,started_at,completed_at,outcome,
    input_tokens,output_tokens,cached_input_tokens,cache_write_input_tokens,reasoning_output_tokens,
    image_input_tokens,image_output_tokens,total_tokens,cost_source,cost_currency,
    cost_amount::text as cost_amount,billing_snapshot_json,provider_observation_json from model_requests mr";
#[derive(Serialize, Deserialize)]
struct Cursor {
    started_at: DateTime<Utc>,
    id: String,
}

pub(super) async fn get(
    tx: &mut Transaction<'_, Postgres>,
    request: GetUsageRecord,
) -> StoreResult<UsageRecord> {
    let mut query = QueryBuilder::new(SELECT);
    query.push(" where mr.id=").push_bind(&request.id);
    push_provider_scope(&mut query, usage_data_scope(request.scope.as_ref()))?;
    let row = query
        .build()
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::NotFound {
            entity: "usage record",
            id: request.id,
            source: None,
        })?;
    decode(row)
}
pub(super) async fn list(
    tx: &mut Transaction<'_, Postgres>,
    request: UsagePageQuery,
) -> StoreResult<UsageRecordPage> {
    let limit = request.limit.get();
    let mut q = QueryBuilder::new(SELECT);
    q.push(" where started_at >= ")
        .push_bind(at(request.filter.start_ms)?)
        .push(" and started_at < ")
        .push_bind(at(request.filter.end_ms)?);
    push_record_filter(
        &mut q,
        &request.filter,
        "coalesce(mr.upstream_model_id,mr.requested_model_id)",
    )?;
    if let Some(cursor) = request.cursor {
        let cursor: Cursor =
            serde_json::from_str(&cursor).map_err(|_| invalid("invalid usage cursor"))?;
        q.push(" and (started_at,id) > (")
            .push_bind(cursor.started_at)
            .push(",")
            .push_bind(cursor.id)
            .push(")");
    }
    q.push(" order by started_at,id limit ")
        .push_bind(i64::from(limit) + 1);
    let mut rows = q.build().fetch(&mut **tx);
    let mut items = Vec::new();
    let mut last = None;
    let mut bytes = 0usize;
    let mut next_cursor = None;
    while let Some(row) = rows.try_next().await.map_err(db_error)? {
        if items.len() == usize::from(limit) {
            next_cursor = last
                .map(|v| serde_json::to_string(&v).map_err(|_| invalid("encode usage cursor")))
                .transpose()?;
            break;
        }
        last = Some(Cursor {
            started_at: row.try_get("started_at").map_err(db_error)?,
            id: row.try_get("id").map_err(db_error)?,
        });
        let record = decode(row)?;
        bytes = bytes
            .checked_add(
                serde_json::to_vec(&record)
                    .map_err(|_| invalid("encode usage record"))?
                    .len(),
            )
            .ok_or_else(|| invalid("usage page byte overflow"))?;
        // 原生观测 JSON 可能较大，流式读取并限制页面，避免先物化两百条大记录
        if bytes > USAGE_DATA_MAX_REQUEST_BYTES {
            return Err(invalid("usage page exceeds 2 MiB; reduce page size"));
        }
        items.push(record);
    }
    Ok(UsageRecordPage { items, next_cursor })
}
fn decode(row: PgRow) -> StoreResult<UsageRecord> {
    Ok(UsageRecord {
        id: row.try_get("id").map_err(db_error)?,
        data: decode_data(&row)?,
        provider_origin: row.try_get("provider_origin").map_err(db_error)?,
        provider_instance_id: row.try_get("provider_instance_id").map_err(db_error)?,
        provider_operation: row.try_get("provider_operation").map_err(db_error)?,
        client_status_code: optional_status(&row, "client_status_code")?,
        upstream_status_code: optional_status(&row, "upstream_status_code")?,
        billing_snapshot: row.try_get("billing_snapshot_json").map_err(db_error)?,
        provider_observation: row.try_get("provider_observation_json").map_err(db_error)?,
    })
}

pub(super) fn decode_data(row: &PgRow) -> StoreResult<UsageRecordData> {
    let token = |name: &str| -> StoreResult<Option<UsageCount>> {
        row.try_get::<Option<i64>, _>(name)
            .map_err(db_error)?
            .map(|v| {
                u64::try_from(v)
                    .map(UsageCount)
                    .map_err(|_| invalid("negative native token count"))
            })
            .transpose()
    };
    let outcome = match row.try_get::<&str, _>("outcome").map_err(db_error)? {
        "running" => UsageOutcome::Running,
        "succeeded" => UsageOutcome::Succeeded,
        "failed" => UsageOutcome::Failed,
        "cancelled" => UsageOutcome::Cancelled,
        "incomplete" => UsageOutcome::Incomplete,
        _ => return Err(invalid("unknown native outcome")),
    };
    let source: String = row.try_get("cost_source").map_err(db_error)?;
    let cost = match (
        row.try_get::<Option<String>, _>("cost_amount")
            .map_err(db_error)?,
        row.try_get::<Option<String>, _>("cost_currency")
            .map_err(db_error)?,
    ) {
        (Some(amount), Some(currency)) => UsageCost::Known {
            source: if source == "provider_reported" {
                UsageCostSource::ProviderReported
            } else {
                UsageCostSource::Calculated
            },
            amount,
            currency,
        },
        _ => UsageCost::Unavailable,
    };
    Ok(UsageRecordData {
        client_key_ref: row.try_get("client_api_key_ref").map_err(db_error)?,
        provider: row.try_get("provider_kind").map_err(db_error)?,
        account_ref: row.try_get("provider_account_ref").map_err(db_error)?,
        requested_model: row.try_get("requested_model_id").map_err(db_error)?,
        model: row.try_get("upstream_model_id").map_err(db_error)?,
        protocol: row.try_get("protocol").map_err(db_error)?,
        operation: row.try_get("operation").map_err(db_error)?,
        endpoint: row.try_get("endpoint").map_err(db_error)?,
        client_transport: row.try_get("client_transport").map_err(db_error)?,
        service_tier: row.try_get("service_tier").map_err(db_error)?,
        started_at_ms: row
            .try_get::<DateTime<Utc>, _>("started_at")
            .map_err(db_error)?
            .timestamp_millis(),
        completed_at_ms: row
            .try_get::<Option<DateTime<Utc>>, _>("completed_at")
            .map_err(db_error)?
            .map(|v| v.timestamp_millis()),
        outcome,
        tokens: UsageTokens {
            input_tokens: token("input_tokens")?,
            output_tokens: token("output_tokens")?,
            cached_input_tokens: token("cached_input_tokens")?,
            cache_write_input_tokens: token("cache_write_input_tokens")?,
            reasoning_output_tokens: token("reasoning_output_tokens")?,
            image_input_tokens: token("image_input_tokens")?,
            image_output_tokens: token("image_output_tokens")?,
            total_tokens: token("total_tokens")?,
        },
        cost,
    })
}

fn cost_parts(cost: &UsageCost) -> (&str, Option<&str>, Option<&str>) {
    match cost {
        UsageCost::Unavailable => ("unavailable", None, None),
        UsageCost::Known {
            source,
            amount,
            currency,
        } => (
            match source {
                UsageCostSource::ProviderReported => "provider_reported",
                UsageCostSource::Calculated => "calculated",
            },
            Some(amount),
            Some(currency),
        ),
    }
}
fn token_values(t: &UsageTokens) -> StoreResult<Vec<Option<i64>>> {
    [
        t.input_tokens,
        t.output_tokens,
        t.cached_input_tokens,
        t.cache_write_input_tokens,
        t.reasoning_output_tokens,
        t.image_input_tokens,
        t.image_output_tokens,
        t.total_tokens,
    ]
    .into_iter()
    .map(|v| {
        v.map(|v| i64::try_from(v.get()).map_err(|_| invalid("native token overflow")))
            .transpose()
    })
    .collect()
}

pub(super) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    changes: &[UsageRecordChange],
) -> StoreResult<Vec<String>> {
    let mut changed_ids = Vec::with_capacity(changes.len());
    for batch in write_batches(changes, UsageRecordChange::id) {
        let ids: Vec<_> = batch.iter().map(UsageRecordChange::id).collect();
        // 在固定顺序下锁住已有请求，再按输入顺序检查状态和缺失项
        let locked: BTreeMap<String, bool> = sqlx::query_as(
            "select id, outcome='running' from model_requests where id=any($1)
             order by id for update",
        )
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?
        .into_iter()
        .collect();
        let failed = batch.iter().enumerate().find_map(|(index, change)| {
            let error = match locked.get(change.id()) {
                Some(true) => StoreError::Conflict {
                    entity: "usage record",
                    id: change.id().into(),
                    kind: crate::ConflictKind::InvalidTransition,
                    source: None,
                },
                None if matches!(change, UsageRecordChange::Update { .. }) => {
                    StoreError::NotFound {
                        entity: "usage record",
                        id: change.id().into(),
                        source: None,
                    }
                }
                _ => return None,
            };
            Some((index, error))
        });
        // 前面各项的数据库约束错误仍优先于更晚的状态错误
        let end = failed.as_ref().map_or(batch.len(), |(index, _)| *index);
        let valid = &batch[..end];
        match valid {
            [] => {}
            [UsageRecordChange::Delete { .. }, ..] => {
                let mut deleted: BTreeSet<String> = sqlx::query_scalar(
                    "delete from model_requests where id=any($1) and outcome<>'running' returning id",
                )
                .bind(&ids[..end])
                .fetch_all(&mut **tx)
                .await
                .map_err(db_error)?
                .into_iter()
                .collect();
                changed_ids.extend(ids[..end].iter().filter_map(|id| deleted.take(*id)));
            }
            [first, ..] => {
                let mut sql = match first {
                    UsageRecordChange::Put { .. } => put(valid)?,
                    _ => update(valid)?,
                };
                // 初次加锁时不存在的 ID 可能已被执行链用于新请求
                let result = sql
                    .build()
                    .persistent(valid.len() == 1)
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?;
                if result.rows_affected() != end as u64 {
                    return Err(invalid(
                        "cannot replace a running request or its recorded provider",
                    ));
                }
                changed_ids.extend(valid.iter().map(|change| change.id().to_owned()));
            }
        }
        if let Some((_, error)) = failed {
            return Err(error);
        }
    }
    Ok(changed_ids)
}

const TOKEN_COLUMNS: [&str; 8] = [
    "input_tokens",
    "output_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "reasoning_output_tokens",
    "image_input_tokens",
    "image_output_tokens",
    "total_tokens",
];

fn put(batch: &[UsageRecordChange]) -> StoreResult<QueryBuilder<Postgres>> {
    let fields = [
        "client_api_key_ref",
        "provider_kind",
        "provider_account_ref",
        "requested_model_id",
        "upstream_model_id",
        "operation",
        "client_transport",
        "service_tier",
        "started_at",
        "recovery_lease_expires_at",
        "completed_at",
        "outcome",
        "request_observation_json",
        "client_status_code",
        "downstream_committed_at",
    ]
    .into_iter()
    .chain(TOKEN_COLUMNS)
    .chain(["cost_source", "cost_amount", "cost_currency"]);
    let mut sql = QueryBuilder::new("insert into model_requests(id");
    for field in fields.clone() {
        sql.push(",").push(field);
    }
    sql.push(") values ");
    let mut rows: Vec<_> = batch.iter().collect();
    rows.sort_unstable_by_key(|change| change.id());
    for (index, change) in rows.into_iter().enumerate() {
        let UsageRecordChange::Put { id, data } = change else {
            unreachable!()
        };
        let outcome = serde_json::to_value(data.outcome).map_err(|_| invalid("invalid outcome"))?;
        let outcome = outcome.as_str().ok_or_else(|| invalid("invalid outcome"))?;
        let end = at(data
            .completed_at_ms
            .ok_or_else(|| invalid("completed time required"))?)?;
        let obs = serde_json::json!({"request":{"configRevision":1,"protocol":data.protocol,"endpoint":data.endpoint,"compact":false},"routing":{"scope":"all","groupRefs":[],"groupNamesSnapshot":[]}});
        let (source, amount, currency) = cost_parts(&data.cost);
        let succeeded = data.outcome == UsageOutcome::Succeeded;
        sql.push(if index == 0 { "(" } else { ",(" });
        let mut row = sql.separated(",");
        row.push_bind(id)
            .push_bind(&data.client_key_ref)
            .push_bind(&data.provider)
            .push_bind(&data.account_ref)
            .push_bind(&data.requested_model)
            .push_bind(&data.model)
            .push_bind(&data.operation)
            .push_bind(&data.client_transport)
            .push_bind(&data.service_tier)
            .push_bind(at(data.started_at_ms)?)
            .push_bind(end)
            .push_bind(end)
            .push_bind(outcome)
            .push_bind(obs)
            .push_bind(succeeded.then_some(200i32))
            .push_bind(succeeded.then_some(end));
        for token in token_values(&data.tokens)? {
            row.push_bind(token);
        }
        row.push_bind(source)
            .push_bind(amount)
            .push_unseparated("::numeric")
            .push_bind(currency);
        sql.push(")");
    }
    sql.push(" on conflict(id) do update set billing_snapshot_json=null");
    for field in fields {
        sql.push(format!(",{field}=excluded.{field}"));
    }
    // 只有无来源的导入记录允许修正平台。与覆盖在同一语句校验，包含加锁后新建的请求。
    sql.push(
        " where model_requests.outcome<>'running'
          and (model_requests.provider_origin is null
               or model_requests.provider_kind is not distinct from excluded.provider_kind)",
    );
    Ok(sql)
}

fn update(batch: &[UsageRecordChange]) -> StoreResult<QueryBuilder<Postgres>> {
    let mut sql = QueryBuilder::new("update model_requests m set billing_snapshot_json=null");
    // SQL NULL 表示未提交 Token 补丁，数组中的 NULL 则明确清空对应字段
    for (index, column) in TOKEN_COLUMNS.into_iter().enumerate() {
        sql.push(format!(
            ",{column}=case when v.tokens is null then m.{column} else v.tokens[{}] end",
            index + 1
        ));
    }
    sql.push(
        ",cost_source=coalesce(v.source,m.cost_source),
               cost_amount=case when v.source is null then m.cost_amount else v.amount::numeric end,
               cost_currency=case when v.source is null then m.cost_currency else v.currency end
             from (values ",
    );
    for (index, change) in batch.iter().enumerate() {
        let UsageRecordChange::Update { id, tokens, cost } = change else {
            unreachable!()
        };
        let values = tokens.as_ref().map(token_values).transpose()?;
        let (source, amount, currency) = match cost {
            None => (None, None, None),
            Some(cost) => {
                let (source, amount, currency) = cost_parts(cost);
                (Some(source), amount, currency)
            }
        };
        sql.push(if index == 0 { "(" } else { ",(" });
        sql.separated(",")
            .push_bind(id)
            .push_bind(values)
            .push_bind(source)
            .push_bind(amount)
            .push_bind(currency);
        sql.push(")");
    }
    sql.push(") as v(id,tokens,source,amount,currency) where m.id=v.id and m.outcome<>'running'");
    Ok(sql)
}
