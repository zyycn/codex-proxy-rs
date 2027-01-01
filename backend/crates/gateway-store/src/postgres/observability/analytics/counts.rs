//! 用完整刻钟计数和同快照源差量定位精确页码，避免每页扫描整个保留期

use super::query::{collection_for, push_collection_filter, push_summary_buckets};
use super::*;
use admin_observability::UsageRecordStatus;
use futures::TryStreamExt;

const MAX_MODEL_HINTS: usize = 16;
const MAX_MODEL_HINT_BYTES: i32 = 1024;

pub(crate) struct UsagePageCounts {
    pub(crate) buckets: BTreeMap<DateTime<Utc>, u64>,
    pub(crate) model_hints: Vec<String>,
}

enum ReadVersion {
    Published,
    Before,
    Current,
    Recovered,
}

impl AnalyticsSnapshot<'_> {
    pub(crate) async fn projected_usage_counts(
        &mut self,
        page: &UsageRecordQuery,
    ) -> StoreResult<Option<UsagePageCounts>> {
        // 错误来源依赖保存的响应正文，汇总与窄事实无法判断
        if matches!(page.status, UsageRecordStatus::Error(Some(_))) {
            return Ok(None);
        }
        let range = page.range;
        let filter = &page.filter;
        let Some(collection) = collection_for(filter, None) else {
            return Ok(None);
        };
        if !self.projection_covers(range) {
            return Ok(None);
        }
        let BucketPlan {
            quarters: buckets,
            spans,
            ..
        } = self.bucket_plan(range, false).await?;
        // 汇总和明细各自保留可用的索引条件，合并返回，空的恢复索引无需单独往返
        let mut query = QueryBuilder::<Postgres>::new("");
        if !buckets.is_empty() {
            push_summary_counts(&mut query, collection, &buckets, page)?;
            query.push(" union all ");
        }
        if !spans.is_empty() {
            push_fact_counts(&mut query, &spans, page, ReadVersion::Published);
            query.push(" union all ");
        }
        let whole = [(range.start, range.end)];
        if self.has_pending_requests().await? {
            for version in [ReadVersion::Before, ReadVersion::Current] {
                push_fact_counts(&mut query, &whole, page, version);
                query.push(" union all ");
            }
        }
        // 常规汇总排除恢复记录，明细列表仍按当前状态筛选这些请求
        push_fact_counts(&mut query, &whole, page, ReadVersion::Recovered);

        let mut counts = BTreeMap::<_, u64>::new();
        let mut additions = Vec::new();
        let mut removals = Vec::new();
        let mut model_hints = filter.model_contains.as_ref().map(|_| BTreeSet::new());
        let mut rows = query.build().fetch(&mut *self.tx);
        while let Some(row) = rows
            .try_next()
            .await
            .map_err(|error| postgres_unavailable("read usage page counts", error))?
        {
            let start = get(&row, "bucket_start")?;
            let count = to_u64(get(&row, "request_count")?)?;
            let source = get::<&str>(&row, "source")?;
            match source {
                "remove" => removals.push((start, count)),
                "add" => additions.push((start, count)),
                "published" | "summary" => {
                    let total = counts.entry(start).or_default();
                    *total = total
                        .checked_add(count)
                        .ok_or_else(|| invalid("usage page count is inconsistent"))?;
                }
                _ => return Err(invalid("invalid usage page count source")),
            }
            if count > 0
                && source == "summary"
                && let Some(hints) = &mut model_hints
            {
                // 超限后继续收齐所有桶的计数，分页直接使用原始筛选
                match get::<Option<&str>>(&row, "model_hint")? {
                    Some(name) if hints.contains(name) => {}
                    Some(name) if hints.len() < MAX_MODEL_HINTS => {
                        hints.insert(name.to_owned());
                    }
                    _ => model_hints = None,
                }
            }
        }
        // UNION ALL 不保证顺序，先撤销待更新的投影，再加入当前版本和已恢复的请求
        for (start, value) in removals {
            let count = counts.entry(start).or_default();
            *count = count
                .checked_sub(value)
                .ok_or_else(|| invalid("usage page count is inconsistent"))?;
        }
        for (start, value) in additions {
            let count = counts.entry(start).or_default();
            *count = count
                .checked_add(value)
                .ok_or_else(|| invalid("usage page count is inconsistent"))?;
        }
        Ok(Some(UsagePageCounts {
            buckets: counts,
            model_hints: model_hints.unwrap_or_default().into_iter().collect(),
        }))
    }
}

fn push_summary_counts(
    query: &mut QueryBuilder<Postgres>,
    collection: &str,
    buckets: &[ObservabilityRange],
    page: &UsageRecordQuery,
) -> StoreResult<()> {
    let filter = &page.filter;
    // 汇总已按请求状态分组，非成功记录直接计数，避免为判断来源回读整个窗口的请求行
    let count = match page.status {
        UsageRecordStatus::Success => "(counts->>'completed_request_count')::bigint",
        UsageRecordStatus::All => {
            "case when outcome='succeeded' then (counts->>'completed_request_count')::bigint else request_count end"
        }
        UsageRecordStatus::Error(_) => "request_count",
    };
    // 先提取计数和命中模型，避免高基数分组排序携带整份 JSON 和维度数组
    // 超长模型仍参与精确计数，只在返回试读提示时限制字节数
    if let Some(needle) = &filter.model_contains {
        let (requested, upstream) = super::query::model_positions(collection);
        query
            .push("select bucket_start,coalesce(sum(matched),0)::bigint as request_count,'summary'::text as source,case when octet_length(min(model_hint)) <= ")
            .push_bind(MAX_MODEL_HINT_BYTES)
            .push(" then min(model_hint) end as model_hint from (select bucket_start,")
            .push(count)
            .push(" as matched,")
            .push(format!("case when strpos(dimensions[{requested}],"))
            .push_bind(needle)
            .push(format!(
                ")>0 then dimensions[{requested}] else dimensions[{upstream}] end as model_hint"
            ));
    } else {
        query
            .push("select bucket_start,coalesce(sum(")
            .push(count)
            .push("),0)::bigint as request_count,'summary'::text as source");
    }
    query
        .push(" from request_analytics_15m a where collection=")
        .push_bind(collection)
        .push(" and schema_version=")
        .push_bind(SCHEMA_VERSION)
        .push(" and histogram_version=")
        .push_bind(HISTOGRAM_VERSION);
    if matches!(page.status, UsageRecordStatus::Error(_)) {
        query.push(" and outcome in ('failed','incomplete')");
    }
    push_summary_buckets(query, buckets);
    push_collection_filter(query, collection, filter)?;
    if filter.model_contains.is_some() {
        // 保留投影边界，防止 PostgreSQL 将表达式推迟到排序后执行
        query.push(" offset 0) as page_counts");
    }
    query.push(" group by bucket_start");
    Ok(())
}

fn push_fact_counts(
    query: &mut QueryBuilder<Postgres>,
    spans: &[(DateTime<Utc>, DateTime<Utc>)],
    page: &UsageRecordQuery,
    version: ReadVersion,
) {
    let filter = &page.filter;
    let (table, source) = match version {
        ReadVersion::Published => ("request_analytics_facts", "published"),
        ReadVersion::Before => ("request_analytics_facts", "remove"),
        ReadVersion::Current | ReadVersion::Recovered => ("model_request_observations", "add"),
    };
    query.push(format!("select date_bin(interval '15 minutes',mr.started_at,timestamptz '2000-01-01 UTC') as bucket_start,count(*)::bigint as request_count,'{source}'::text as source"));
    if filter.model_contains.is_some() {
        query.push(",null::text as model_hint");
    }
    query.push(format!(" from {table} mr"));
    if matches!(version, ReadVersion::Before | ReadVersion::Current) {
        query.push(" join request_analytics_pending_requests p on p.request_id=mr.id");
    }
    if let [(start, end)] = spans {
        query
            .push(" where mr.started_at >= ")
            .push_bind(*start)
            .push(" and mr.started_at < ")
            .push_bind(*end);
    } else {
        // 未覆盖段已合并且互不相交，按段走时间索引，不按脏桶数量拼接 SQL
        let (starts, ends): (Vec<_>, Vec<_>) = spans.iter().copied().unzip();
        query
            .push(" join unnest(")
            .push_bind(starts)
            .push("::timestamptz[],")
            .push_bind(ends)
            .push(
                "::timestamptz[]) as bounds(lo,hi)
                 on mr.started_at >= bounds.lo and mr.started_at < bounds.hi where true",
            );
    }
    if matches!(version, ReadVersion::Recovered) {
        // 恢复约束保证两列成对出现，显式限定引用以使用恢复请求的部分索引
        query.push(" and mr.recovery_request_id is not null and mr.recovered_at is not null");
    } else {
        push_unrecovered_request_filter(query, "mr");
    }
    push_usage_record_status(query, page.status, &filter.scope);
    push_usage_filter(query, filter, "mr");
    query.push(" group by bucket_start");
}
