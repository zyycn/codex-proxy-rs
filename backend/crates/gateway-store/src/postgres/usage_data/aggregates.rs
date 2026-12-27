//! 在既有聚合表中维护调用方贡献，主键覆盖不追加去重账本

use super::super::observability::AGGREGATE_COLLECTION;
use super::*;
use sqlx::QueryBuilder;
use std::collections::BTreeMap;

fn dimensions(key: &UsageAggregateKey) -> [&str; 7] {
    let d = &key.dimensions;
    [
        d.provider.as_deref().unwrap_or_default(),
        d.model.as_deref().unwrap_or_default(),
        d.account_ref.as_deref().unwrap_or_default(),
        d.client_key_ref.as_deref().unwrap_or_default(),
        d.operation.as_deref().unwrap_or_default(),
        d.transport.as_deref().unwrap_or_default(),
        &key.key,
    ]
}

fn identity(change: &UsageAggregateChange) -> &UsageAggregateKey {
    match change {
        UsageAggregateChange::Delete { identity } => identity,
        UsageAggregateChange::Put { aggregate } => &aggregate.identity,
    }
}

pub(super) async fn write(
    tx: &mut Transaction<'_, Postgres>,
    changes: Vec<UsageAggregateChange>,
) -> StoreResult<Vec<UsageAggregateKey>> {
    for batch in write_batches(&changes, |change| {
        let key = identity(change);
        (key.bucket_start_ms, dimensions(key))
    }) {
        // 覆盖和删除都由数据库按完整键排序后加锁，避免依赖客户端排序规则
        let mut sql = QueryBuilder::new("with incoming as (values ");
        for (index, change) in batch.iter().enumerate() {
            let key = identity(change);
            sql.push(if index == 0 { "(" } else { ",(" });
            let mut row = sql.separated(",");
            row.push_bind(at(key.bucket_start_ms)?)
                .push_bind(dimensions(key));
            if let UsageAggregateChange::Put { aggregate } = change {
                let counts: BTreeMap<_, _> = aggregate
                    .counts
                    .iter()
                    .map(|(metric, value)| (*metric, value.get()))
                    .collect();
                row.push_bind(sqlx::types::Json(counts))
                    .push_bind(sqlx::types::Json(&aggregate.costs));
            }
            sql.push(")");
        }
        match batch[0] {
            UsageAggregateChange::Delete { .. } => {
                sql.push(
                    "), locked as (
                     select bucket_start, collection, dimensions, outcome
                     from request_analytics_1h a
                     join incoming i(bucket_start,dimensions) using(bucket_start,dimensions)
                     where collection = ",
                )
                .push_bind(AGGREGATE_COLLECTION)
                .push(
                    " and outcome = ''
                     order by bucket_start, dimensions for update of a)
                     delete from request_analytics_1h a using locked l
                     where (a.bucket_start, a.collection, a.dimensions, a.outcome) =
                           (l.bucket_start, l.collection, l.dimensions, l.outcome)",
                );
            }
            UsageAggregateChange::Put { .. } => {
                sql.push(
                    ") insert into request_analytics_1h(
                        bucket_start,collection,dimensions,outcome,schema_version,
                        histogram_version,counts,costs,distributions)
                     select bucket_start,",
                )
                .push_bind(AGGREGATE_COLLECTION)
                .push(
                    ",dimensions,'',0,0,counts,costs,'{}'
                     from incoming i(bucket_start,dimensions,counts,costs)
                     order by bucket_start,dimensions
                     on conflict(bucket_start,collection,dimensions,outcome) do update
                     set counts=excluded.counts,costs=excluded.costs",
                );
            }
        }
        sql.build()
            .persistent(batch.len() == 1)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    }
    Ok(changes
        .into_iter()
        .map(|change| match change {
            UsageAggregateChange::Delete { identity } => identity,
            UsageAggregateChange::Put { aggregate } => aggregate.identity,
        })
        .collect())
}

pub(super) async fn list(
    tx: &mut Transaction<'_, Postgres>,
    request: UsagePageQuery,
) -> StoreResult<UsageAggregatePage> {
    let limit = request.limit.get();
    let mut q = QueryBuilder::new(
        "select bucket_start,dimensions,counts,costs from request_analytics_1h where collection=",
    );
    q.push_bind(AGGREGATE_COLLECTION)
        .push(" and bucket_start >= ")
        .push_bind(at(request.filter.start_ms)?)
        .push(" and bucket_start < ")
        .push_bind(at(request.filter.end_ms)?);
    for (index, value) in [
        (1, request.filter.provider),
        (2, request.filter.model),
        (3, request.filter.account_ref),
        (4, request.filter.client_key_ref),
    ] {
        if let Some(value) = value {
            q.push(format!(" and dimensions[{index}]="))
                .push_bind(value);
        }
    }
    if let Some(cursor) = request.cursor {
        let identity: UsageAggregateKey =
            serde_json::from_str(&cursor).map_err(|_| invalid("invalid aggregate cursor"))?;
        q.push(" and (bucket_start,dimensions) > (")
            .push_bind(at(identity.bucket_start_ms)?)
            .push(",")
            .push_bind(dimensions(&identity))
            .push(")");
    }
    q.push(" order by bucket_start,dimensions limit ")
        .push_bind(i64::from(limit) + 1);
    let mut rows = q.build().fetch_all(&mut **tx).await.map_err(db_error)?;
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let d: Vec<String> = row.try_get("dimensions").map_err(db_error)?;
        if d.len() != 7 {
            return Err(invalid("invalid aggregate dimensions"));
        }
        let optional = |i: usize| (!d[i].is_empty()).then(|| d[i].clone());
        let counts: sqlx::types::Json<BTreeMap<UsageMetric, i64>> =
            row.try_get("counts").map_err(db_error)?;
        let costs: sqlx::types::Json<BTreeMap<String, String>> =
            row.try_get("costs").map_err(db_error)?;
        items.push(UsageAggregate {
            identity: UsageAggregateKey {
                bucket_start_ms: row
                    .try_get::<DateTime<Utc>, _>("bucket_start")
                    .map_err(db_error)?
                    .timestamp_millis(),
                dimensions: UsageDimensions {
                    provider: optional(0),
                    model: optional(1),
                    account_ref: optional(2),
                    client_key_ref: optional(3),
                    operation: optional(4),
                    transport: optional(5),
                },
                key: d[6].clone(),
            },
            counts: counts
                .0
                .into_iter()
                .map(|(k, v)| (k, UsageDelta(v)))
                .collect(),
            costs: costs.0,
        });
    }
    let next_cursor = if more {
        items
            .last()
            .map(|item| {
                serde_json::to_string(&item.identity)
                    .map_err(|_| invalid("encode aggregate cursor"))
            })
            .transpose()?
    } else {
        None
    };
    Ok(UsageAggregatePage { items, next_cursor })
}
