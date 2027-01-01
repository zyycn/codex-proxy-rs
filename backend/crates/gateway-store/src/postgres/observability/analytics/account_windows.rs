//! 在同一读取快照内按账号和精确起止时间批量汇总额度窗口

use super::accounts::{push_account_summary_totals, usage_fact_aggregate_sql};
use super::contributions::{merge_contribution_row, push_contribution_totals};
use super::*;

type Models = BTreeMap<String, MetricState>;

// 一个窗口可拆成多个互斥区间，保留原序号以区分同一账号的重叠窗口
#[derive(Default)]
struct Ranges<'a> {
    slots: Vec<i64>,
    accounts: Vec<&'a str>,
    starts: Vec<DateTime<Utc>>,
    ends: Vec<DateTime<Utc>>,
}

impl<'a> Ranges<'a> {
    fn push(&mut self, slot: i64, account: &'a str, range: ObservabilityRange) {
        self.slots.push(slot);
        self.accounts.push(account);
        self.starts.push(range.start);
        self.ends.push(range.end);
    }

    fn query(&self) -> QueryBuilder<Postgres> {
        let mut q = QueryBuilder::new("with ranges as (select * from unnest(");
        q.push_bind(&self.slots)
            .push("::bigint[],")
            .push_bind(&self.accounts)
            .push("::text[],")
            .push_bind(&self.starts)
            .push("::timestamptz[],")
            .push_bind(&self.ends)
            .push("::timestamptz[]) as r(slot,account_id,lo,hi)) ");
        q
    }
}

impl AnalyticsSnapshot<'_> {
    pub(super) async fn quota_window_states<'a>(
        &mut self,
        windows: impl Iterator<Item = (&'a str, DateTime<Utc>, DateTime<Utc>)>,
    ) -> StoreResult<Vec<Models>> {
        let mut all = Ranges::default();
        let mut projected = Ranges::default();
        let mut source = Ranges::default();
        for (index, (account, start, end)) in windows.enumerate() {
            let slot = i64::try_from(index).map_err(|_| invalid("too many quota windows"))?;
            let range = ObservabilityRange { start, end };
            all.push(slot, account, range);
            if self.projection_covers(range) {
                projected.push(slot, account, range);
            } else {
                source.push(slot, account, range);
            }
        }
        let mut states = vec![Models::new(); all.slots.len()];
        if states.is_empty() {
            return Ok(states);
        }
        let mut repairs = BTreeSet::new();
        let spans = self.window_summaries(&projected, &mut states).await?;
        self.window_facts(&spans, WindowFacts::Spans, &mut states, &mut repairs)
            .await?;
        self.window_facts(&source, WindowFacts::Source, &mut states, &mut repairs)
            .await?;
        if !projected.slots.is_empty() && self.has_pending_requests().await? {
            // 已发布的汇总和事实均按开始时间计入旧版本，先还原为当前源版本
            self.window_facts(&projected, WindowFacts::Previous, &mut states, &mut repairs)
                .await?;
            self.window_facts(&projected, WindowFacts::Current, &mut states, &mut repairs)
                .await?;
        }
        // 本机请求按完成时间归属，汇入用量仍按来源时间归属
        self.window_facts(&all, WindowFacts::Incoming, &mut states, &mut repairs)
            .await?;
        self.window_facts(
            &all,
            WindowFacts::Outgoing(&projected.slots),
            &mut states,
            &mut repairs,
        )
        .await?;
        self.repair_window_extrema(&all, &mut states, repairs)
            .await?;
        let mut q = all.query();
        q.push(
            ", matching as materialized (
            select w.slot as output_bucket, a.dimensions[2] as name, a.counts, a.costs
            from ranges w join request_analytics_1h a on a.dimensions[3]=w.account_id
            and a.bucket_start >= w.lo and a.bucket_start < w.hi where a.collection=",
        )
        .push_bind(AGGREGATE_COLLECTION);
        push_builtin_contribution_filter(&mut q);
        push_contribution_totals(&mut q, None, true, true, false);
        for row in q
            .build()
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("read quota window contributions", error))?
        {
            let slot: i64 = get(&row, "output_bucket")?;
            let state = states[slot as usize].entry(get(&row, "name")?).or_default();
            merge_contribution_row(state, &row)?;
        }
        Ok(states)
    }

    async fn window_summaries<'a>(
        &mut self,
        ranges: &Ranges<'a>,
        states: &mut [Models],
    ) -> StoreResult<Ranges<'a>> {
        let (Some(&start), Some(&end)) = (ranges.starts.iter().min(), ranges.ends.iter().max())
        else {
            return Ok(Ranges::default());
        };
        let dirty = self
            .dirty_buckets(ObservabilityRange { start, end })
            .await?;
        let mut hours = Ranges::default();
        let mut quarters = Ranges::default();
        let mut spans = Ranges::default();
        for (index, &slot) in ranges.slots.iter().enumerate() {
            let account = ranges.accounts[index];
            let range = ObservabilityRange {
                start: ranges.starts[index],
                end: ranges.ends[index],
            };
            let plan = BucketPlan::for_range(range, true, &dirty)?;
            for bucket in plan.hours {
                hours.push(slot, account, bucket);
            }
            for bucket in plan.quarters {
                quarters.push(slot, account, bucket);
            }
            for (start, end) in plan.spans {
                spans.push(slot, account, ObservabilityRange { start, end });
            }
        }
        for (table, buckets) in [
            ("request_analytics_1h", hours),
            ("request_analytics_15m", quarters),
        ] {
            if buckets.slots.is_empty() {
                continue;
            }
            let mut q = buckets.query();
            // 逐区间匹配账号和时间联合索引，避免大页的短区间被合并为整表扫描
            q.push(format!(
                ", selected as materialized (
                select w.slot as group_id, a.* from ranges w cross join lateral (
                    select coalesce(nullif(dimensions[4],''),dimensions[3]) as model,
                           outcome,counts,costs,last_used_at
                    from {table} where collection='account_model' and dimensions[1]=w.account_id
                    and bucket_start >= w.lo and bucket_start < w.hi and schema_version="
            ))
            .push_bind(SCHEMA_VERSION)
            .push(" and histogram_version=")
            .push_bind(HISTOGRAM_VERSION);
            query::push_builtin_summary_filter(&mut q, "account_model")?;
            q.push(" offset 0) a");
            push_account_summary_totals(&mut q, true);
            for row in q
                .build()
                .fetch_all(&mut *self.tx)
                .await
                .map_err(|error| postgres_unavailable("read quota window summaries", error))?
            {
                let slot: i64 = get(&row, "group_id")?;
                states[slot as usize]
                    .entry(get(&row, "model")?)
                    .or_default()
                    .merge(&MetricState::decode(&row)?)?;
            }
        }
        Ok(spans)
    }

    async fn window_facts(
        &mut self,
        ranges: &Ranges<'_>,
        kind: WindowFacts<'_>,
        states: &mut [Models],
        repairs: &mut BTreeSet<(i64, String)>,
    ) -> StoreResult<()> {
        if ranges.slots.is_empty() {
            return Ok(());
        }
        let mut query = ranges.query();
        kind.push_matching(
            &mut query,
            !self.status.building && self.projection_compatible(),
        );
        query.push(usage_fact_aggregate_sql(
            "matching",
            true,
            "mr.slot",
            "mr.window_cost_source",
        ));
        query.push(" group by mr.slot,mr.cost_currency,coalesce(mr.upstream_model_id,mr.requested_model_id,'')");
        let rows = query
            .build()
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("read quota window facts", error))?;
        for row in rows {
            let slot: i64 = get(&row, "group_id")?;
            let model: String = get(&row, "model")?;
            let models = &mut states[slot as usize];
            let delta = MetricState::decode(&row)?;
            if matches!(kind, WindowFacts::Previous | WindowFacts::Outgoing(_)) {
                let state = models
                    .get_mut(&model)
                    .ok_or_else(|| invalid("quota window state is missing"))?;
                let rebuild = incremental::subtract(state, &delta, &MetricState::default())?;
                if state.count("request_count") == 0 {
                    models.remove(&model);
                } else if rebuild {
                    repairs.insert((slot, model));
                }
            } else {
                models.entry(model).or_default().merge(&delta)?;
            }
        }
        Ok(())
    }

    async fn repair_window_extrema(
        &mut self,
        ranges: &Ranges<'_>,
        states: &mut [Models],
        repairs: BTreeSet<(i64, String)>,
    ) -> StoreResult<()> {
        if repairs.is_empty() {
            return Ok(());
        }
        // 极值和实际零费用币种不能靠减法恢复，只回查发生撤销的窗口和模型
        let (slots, models): (Vec<_>, Vec<_>) = repairs.into_iter().unzip();
        let mut q = ranges.query();
        let completed = completed_builtin_usage_predicate("mr");
        q.push(
            "select r.slot,r.model,max(mr.started_at) as last_used_at,
                array_agg(distinct mr.cost_currency) filter(
                    where mr.cost_currency is not null and mr.cost_amount is not null
                ) as currencies from unnest(",
        )
        .push_bind(slots)
        .push("::bigint[],")
        .push_bind(models)
        .push(format!(
            "::text[]) r(slot,model) join ranges w using(slot)
            left join model_requests mr on mr.provider_account_ref=w.account_id
             and coalesce(mr.upstream_model_id,mr.requested_model_id,'')=r.model
             and mr.completed_at >= w.lo and mr.completed_at < w.hi
             and mr.recovered_at is null and {completed}"
        ));
        push_builtin_request_filter(&mut q, "mr");
        q.push(" group by r.slot,r.model");
        for row in q
            .build()
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("repair quota window extrema", error))?
        {
            let slot: i64 = get(&row, "slot")?;
            let model: String = get(&row, "model")?;
            if let Some(state) = states[slot as usize].get_mut(&model) {
                state.last_used_at = get(&row, "last_used_at")?;
                let currencies =
                    get::<Option<Vec<String>>>(&row, "currencies")?.unwrap_or_default();
                state
                    .costs
                    .retain(|currency, _| currencies.contains(currency));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum WindowFacts<'a> {
    Source,
    Spans,
    Previous,
    Current,
    Incoming,
    Outgoing(&'a [i64]),
}

impl WindowFacts<'_> {
    fn push_matching(self, query: &mut QueryBuilder<Postgres>, complete_projection: bool) {
        let builtin = builtin_request_predicate("mr");
        let started = match self {
            Self::Incoming => "mr.started_at < w.lo",
            _ => "mr.started_at >= w.lo and mr.started_at < w.hi",
        };
        let completed = match self {
            Self::Incoming => Some("mr.completed_at >= w.lo and mr.completed_at < w.hi"),
            Self::Outgoing(_) => Some("mr.completed_at >= w.hi"),
            _ => None,
        };
        if matches!(self, Self::Spans) {
            // OFFSET 0 保留全部行，让每段零散区间独立走索引
            query.push(format!(
                ", matching as (
                    select w.slot, f.*, f.cost_source as window_cost_source from ranges w cross join lateral (
                        select * from request_analytics_facts mr
                        where mr.provider_account_ref=w.account_id and {started}
                        and {builtin} and mr.recovered_at is null offset 0
                    ) f) "
            ));
            return;
        }
        let indexed = completed.filter(|_| complete_projection);
        if let Some(completed) = indexed {
            // 先从完成时间索引读取开始时间，只为跨界项查 ID，避免逐条回表
            // 同一账号可能有同时开始的请求，合并待投影 ID 后仍按源记录复核两个边界
            query.push(format!(
                ", boundary_requests as (
                    select a.id from ranges w cross join lateral (
                        select mr.started_at from request_analytics_facts mr
                        where mr.provider_account_ref=w.account_id and mr.outcome <> 'running'
                        and mr.completed_at is not null and {completed} offset 0
                    ) mr join request_analytics_facts a
                      on a.provider_account_ref=w.account_id and a.started_at=mr.started_at
                    where {started}
                    union select request_id from request_analytics_pending_requests) "
            ));
        }
        let table = if matches!(self, Self::Previous) {
            "request_analytics_facts"
        } else {
            "model_requests"
        };
        query.push(", matching as (select w.slot, mr.*, ");
        match self {
            Self::Previous => query.push("mr.cost_source"),
            // 撤出跨界请求时沿用窗口已计入的分类。只有未待修正的跨界计数需要按主键核对。
            Self::Outgoing(slots) if !slots.is_empty() => query
                .push("coalesce(case when mr.operation='count_tokens' and w.slot=any(")
                .push_bind(slots.to_vec())
                .push(") then (select f.cost_source from request_analytics_facts f where f.id=mr.id
                       and not exists(select 1 from request_analytics_pending_requests p where p.request_id=mr.id))
                       end, ")
                .push(usage_cost_source("mr"))
                .push(")"),
            _ => query.push(usage_cost_source("mr")),
        };
        query.push(format!(" as window_cost_source from {table} mr"));
        if indexed.is_some() {
            query.push(" join boundary_requests b on b.id=mr.id");
        } else if matches!(self, Self::Previous | Self::Current) {
            query.push(" join request_analytics_pending_requests p on p.request_id=mr.id");
        }
        query.push(format!(
            " join ranges w on w.account_id=mr.provider_account_ref where {started} and {builtin}"
        ));
        if let Some(completed) = completed {
            query.push(format!(
                " and mr.outcome <> 'running' and mr.completed_at is not null and {completed}"
            ));
        }
        push_unrecovered_request_filter(query, "mr");
        query.push(") ");
    }
}
