//! 在一致性快照中选择互斥的小时、十五分钟与窄事实区间

use super::*;
use futures::TryStreamExt;

pub(super) struct BucketPlan {
    pub(super) hours: Vec<ObservabilityRange>,
    pub(super) quarters: Vec<ObservabilityRange>,
    pub(super) spans: Vec<(DateTime<Utc>, DateTime<Utc>)>,
}

pub(crate) struct AnalyticsSnapshot<'a> {
    pub tx: sqlx::Transaction<'a, Postgres>,
    pub(super) status: AnalyticsStatus,
    approximate: bool,
}

#[derive(Clone, Copy)]
pub(super) enum DistributionRead {
    None,
    // 只供窄摘要读取样本统计；不把缺少桶的状态用于百分位或持久化
    Statistics,
    Full,
}

#[derive(Clone, Copy)]
pub(super) struct ReadSelection<'a> {
    pub(super) distributions: DistributionRead,
    pub(super) costs: bool,
    pub(super) keys: Option<&'a [String]>,
    pub(super) counters: Option<&'a [&'a str]>,
    pub(super) distribution_names: Option<&'a [&'a str]>,
}

impl ReadSelection<'_> {
    const FULL: Self = Self {
        distributions: DistributionRead::Full,
        costs: true,
        keys: None,
        counters: None,
        distribution_names: None,
    };
}

impl<'a> AnalyticsSnapshot<'a> {
    pub async fn new(connection: &'a mut ObservabilityConnection) -> StoreResult<Self> {
        Self::begin(connection, true).await
    }

    pub(crate) async fn new_for_accounts(
        connection: &'a mut ObservabilityConnection,
    ) -> StoreResult<Self> {
        Self::begin(connection, false).await
    }

    async fn begin(
        connection: &'a mut ObservabilityConnection,
        require_current_schema: bool,
    ) -> StoreResult<Self> {
        let mut tx = begin_snapshot(connection).await?;
        // 时间跨度和分组选择性差异很大，通用计划会把长区间误估成短区间
        // 仅当前只读事务使用实际参数规划，不改变连接池后续事务的计划策略
        sqlx::query("set local plan_cache_mode = force_custom_plan")
            .execute(&mut *tx)
            .await
            .map_err(|error| postgres_unavailable("plan analytics with actual bounds", error))?;
        let status = worker::query_status(&mut tx).await?;
        if require_current_schema
            && (status.schema_version != SCHEMA_VERSION as u32
                || status.histogram_version != HISTOGRAM_VERSION as u32)
        {
            return Err(unavailable(
                "request analytics is building; retry after the background projection completes",
            ));
        }
        Ok(Self {
            tx,
            status,
            approximate: false,
        })
    }

    pub fn require_visible(&self, range: Option<ObservabilityRange>) -> StoreResult<()> {
        if self.status.building
            && !range.is_some_and(|range| {
                self.status
                    .coverage_start
                    .is_some_and(|start| range.start >= start)
                    && self.status.coverage_end.is_some()
            })
        {
            return Err(unavailable(
                "request analytics has not backfilled the complete requested range",
            ));
        }
        // 源清理尚未投影时继续读取已发布事实，Worker 在同一事务撤销事实与汇总贡献
        Ok(())
    }

    pub fn metadata(&self) -> admin_observability::AnalyticsMetadata {
        let generated_at = Utc::now();
        admin_observability::AnalyticsMetadata {
            coverage_start: self.status.coverage_start,
            coverage_end: self.status.coverage_end,
            generated_at,
            lag_seconds: self.status.oldest_pending_at.map_or(0, |time| {
                generated_at
                    .signed_duration_since(time)
                    .num_seconds()
                    .max(0) as u64
            }),
            state: if self.status.building {
                admin_observability::AnalyticsState::Building
            } else if self.status.oldest_pending_at.is_some() {
                admin_observability::AnalyticsState::Lagging
            } else {
                admin_observability::AnalyticsState::Ready
            },
            percentiles_approximate: self.approximate,
            generation: self.status.generation.max(0) as u64,
            schema_version: self.status.schema_version,
            histogram_version: self.status.histogram_version,
        }
    }

    pub async fn finish(self) -> StoreResult<()> {
        self.tx
            .commit()
            .await
            .map_err(|error| postgres_unavailable("complete analytics query snapshot", error))
    }

    pub async fn totals(&mut self) -> StoreResult<DashboardTotals> {
        self.require_visible(None)?;
        let bounds=sqlx::query("select least((select started_at from request_analytics_facts order by started_at,id limit 1),(select bucket_start from request_analytics_1h where collection='usage_contribution' order by bucket_start limit 1)) as first_started_at,greatest((select started_at from request_analytics_facts order by started_at desc,id desc limit 1),(select bucket_start from request_analytics_1h where collection='usage_contribution' order by bucket_start desc limit 1)) as last_started_at")
            .fetch_one(&mut *self.tx).await.map_err(|error|postgres_unavailable("read retained analytics bounds",error))?;
        let start =
            get::<Option<DateTime<Utc>>>(&bounds, "first_started_at")?.unwrap_or_else(Utc::now);
        let last = get::<Option<DateTime<Utc>>>(&bounds, "last_started_at")?.unwrap_or(start);
        // 保留期总量没有用户边界，向外对齐完整桶避免反复扫描首尾热桶
        let range = ObservabilityRange {
            start: bucket_for(start, 900)?,
            end: bucket_for(last, 900)?
                .checked_add_signed(TimeDelta::minutes(15))
                .ok_or_else(|| invalid("analytics time boundary overflow"))?,
        };
        let states = self
            .load_selected(
                range,
                &UsageRecordFilter::default(),
                None,
                None,
                Default::default(),
                ReadSelection {
                    distributions: DistributionRead::None,
                    ..ReadSelection::FULL
                },
            )
            .await?;
        let state = merge_states(states.into_values())?;
        Ok(DashboardTotals {
            request_count: state.count("request_count"),
            input_tokens: state.count("input_tokens"),
            cached_input_tokens: state.count("cached_input_tokens"),
            total_tokens: state.count("total_tokens"),
            billing_usd: state
                .costs()?
                .into_iter()
                .find(|value| value.currency == "USD")
                .map(|value| value.amount),
        })
    }

    pub async fn dashboard_card_metrics(
        &mut self,
        range: ObservabilityRange,
    ) -> StoreResult<RequestMetrics> {
        // 日对比只读取卡片计数，复用整桶汇总及脏桶回读，不加载费用和延迟分布
        let states = self
            .load_selected(
                range,
                &UsageRecordFilter::default(),
                None,
                None,
                Default::default(),
                ReadSelection {
                    distributions: DistributionRead::None,
                    costs: false,
                    keys: None,
                    counters: Some(&[
                        "request_count",
                        "input_tokens",
                        "output_tokens",
                        "cached_input_tokens",
                        "total_tokens",
                    ]),
                    distribution_names: None,
                },
            )
            .await?;
        merge_states(states.into_values())?.request_metrics()
    }

    pub async fn summary(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
    ) -> StoreResult<UsageSummaryObservation> {
        // 摘要只需要均值的样本数，不排序分位数、展开直方图或再按 Provider 聚合
        let states = self
            .load_selected(
                range,
                filter,
                None,
                None,
                Default::default(),
                ReadSelection {
                    distributions: DistributionRead::Statistics,
                    costs: true,
                    keys: None,
                    counters: Some(&[
                        "request_count",
                        "success_count",
                        "failure_count",
                        "cancelled_count",
                        "incomplete_count",
                        "caller_error_count",
                        "input_tokens",
                        "output_tokens",
                        "cached_input_tokens",
                        "cache_write_input_tokens",
                        "reasoning_output_tokens",
                        "total_tokens",
                        "latency_ms_sum",
                        "attempt_count",
                        "attempt_success_count",
                        "attempt_failure_count",
                        "attempt_cancelled_count",
                        "attempt_incomplete_count",
                        "rate_limited_count",
                        "auth_failure_count",
                        "provider_5xx_count",
                        "provider_reported_count",
                        "calculated_count",
                        "unavailable_count",
                    ]),
                    distribution_names: Some(&["latency_ms"]),
                },
            )
            .await?;
        let state = merge_states(states.into_values())?;
        Ok(UsageSummaryObservation {
            analytics: self.metadata(),
            range,
            requests: state.request_summary_metrics(),
            attempts: state.attempts()?,
        })
    }

    async fn overview_from_state(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        state: MetricState,
    ) -> StoreResult<UsageOverview> {
        // Provider 列表只消费计数，不重复合并费用与分布
        let provider_states = self
            .load_selected(
                range,
                filter,
                Some(DiagnosticDimension::Provider),
                None,
                Default::default(),
                ReadSelection {
                    distributions: DistributionRead::None,
                    costs: false,
                    keys: None,
                    counters: Some(&[
                        "request_count",
                        "attempt_count",
                        "failure_count",
                        "total_tokens",
                    ]),
                    distribution_names: None,
                },
            )
            .await?;
        let mut providers = provider_states
            .into_iter()
            .map(|((_, name), state)| ProviderObservation {
                provider_kind: name,
                request_count: state.count("request_count"),
                attempt_count: state.count("attempt_count"),
                failure_count: state.count("failure_count"),
                total_tokens: state.count("total_tokens"),
            })
            .collect::<Vec<_>>();
        providers.sort_by(|a, b| {
            b.request_count
                .cmp(&a.request_count)
                .then(a.provider_kind.cmp(&b.provider_kind))
        });
        Ok(UsageOverview {
            range,
            requests: state.request_metrics()?,
            attempts: state.attempts()?,
            providers,
            analytics: self.metadata(),
        })
    }

    pub async fn trend(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
        include_costs: bool,
    ) -> StoreResult<Vec<RequestMetricPoint>> {
        let states = self
            .load_selected(
                range,
                filter,
                None,
                Some(granularity),
                timezone,
                ReadSelection {
                    costs: include_costs,
                    ..ReadSelection::FULL
                },
            )
            .await?;
        metric_points(range, granularity, timezone, &states, include_costs)
    }

    pub async fn dashboard_metrics(
        &mut self,
        range: ObservabilityRange,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> StoreResult<(RequestMetrics, Vec<RequestMetricPoint>)> {
        // 首页只合并请求指标和费用覆盖率，跳过尝试次数、图片计数与调度分布
        let (total, trend, _) = self
            .selected_trend(
                range,
                &UsageRecordFilter::default(),
                granularity,
                timezone,
                ReadSelection {
                    costs: false,
                    counters: Some(&[
                        "request_count",
                        "success_count",
                        "failure_count",
                        "cancelled_count",
                        "incomplete_count",
                        "caller_error_count",
                        "input_tokens",
                        "output_tokens",
                        "cached_input_tokens",
                        "cache_write_input_tokens",
                        "reasoning_output_tokens",
                        "total_tokens",
                        "cache_eligible_request_count",
                        "cache_hit_request_count",
                        "first_token_ms_sum",
                        "latency_ms_sum",
                        "provider_reported_count",
                        "calculated_count",
                        "unavailable_count",
                    ]),
                    distribution_names: Some(&["latency_ms", "first_token_ms", "throughput"]),
                    ..ReadSelection::FULL
                },
            )
            .await?;
        Ok((total.request_metrics()?, trend))
    }

    pub async fn insights(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
        include_concurrency: bool,
    ) -> StoreResult<(
        UsageOverview,
        Vec<RequestMetricPoint>,
        Vec<admin_observability::UsageProjectedCostPoint>,
        Vec<admin_observability::UsageConcurrencyPoint>,
    )> {
        let (total, trend, costs) = self
            .selected_trend(range, filter, granularity, timezone, ReadSelection::FULL)
            .await?;
        let concurrency = if include_concurrency {
            self.concurrency(range, filter, granularity, timezone)
                .await?
        } else {
            Vec::new()
        };
        let overview = self.overview_from_state(range, filter, total).await?;
        Ok((overview, trend, costs, concurrency))
    }

    pub async fn metric(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
        metric: admin_observability::UsageInsightMetric,
    ) -> StoreResult<admin_observability::UsageInsightsObservation> {
        use admin_observability::UsageInsightMetric;
        let distribution_names: &[&str] = match metric {
            UsageInsightMetric::Latency => &["latency_ms"],
            UsageInsightMetric::FirstToken => &["first_token_ms"],
            UsageInsightMetric::Throughput => &["throughput"],
            UsageInsightMetric::Load => &["admission_decision_ms", "account_selection_wait_ms"],
            _ => &[],
        };
        let costs = matches!(
            metric,
            UsageInsightMetric::Cost | UsageInsightMetric::Savings | UsageInsightMetric::Cache
        );
        let counters: &[&str] = match metric {
            UsageInsightMetric::Health => &[
                "request_count",
                "success_count",
                "failure_count",
                "cancelled_count",
                "incomplete_count",
                "caller_error_count",
            ],
            // 成本视图均显示费用、节省、溢价、单次成功费用与覆盖率汇总
            UsageInsightMetric::Cost | UsageInsightMetric::Savings => &[
                "request_count",
                "success_count",
                "provider_reported_count",
                "calculated_count",
                "unavailable_count",
            ],
            UsageInsightMetric::Cache => &[
                "request_count",
                "success_count",
                "input_tokens",
                "cached_input_tokens",
                "cache_hit_request_count",
                "cache_eligible_request_count",
                "provider_reported_count",
                "calculated_count",
                "unavailable_count",
            ],
            _ => &["request_count"],
        };
        let selection = ReadSelection {
            distributions: if distribution_names.is_empty() {
                DistributionRead::None
            } else {
                DistributionRead::Full
            },
            costs,
            keys: None,
            counters: Some(counters),
            distribution_names: Some(distribution_names),
        };
        let (total, trend, projected_costs) = self
            .selected_trend(range, filter, granularity, timezone, selection)
            .await?;
        let concurrency = if metric == UsageInsightMetric::Load {
            self.concurrency(range, filter, granularity, timezone)
                .await?
        } else {
            Vec::new()
        };
        let overview = UsageOverview {
            range,
            requests: total.request_metrics()?,
            attempts: total.attempts()?,
            providers: Vec::new(),
            analytics: self.metadata(),
        };
        Ok(admin_observability::UsageInsightsObservation {
            overview: admin_usage_overview(overview),
            trend: trend.into_iter().map(admin_request_metric_point).collect(),
            costs: projected_costs,
            concurrency,
        })
    }

    async fn selected_trend(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
        selection: ReadSelection<'_>,
    ) -> StoreResult<(
        MetricState,
        Vec<RequestMetricPoint>,
        Vec<admin_observability::UsageProjectedCostPoint>,
    )> {
        let states = self
            .load_selected(range, filter, None, Some(granularity), timezone, selection)
            .await?;
        let trend = metric_points(range, granularity, timezone, &states, selection.costs)?;
        let projected_costs = if selection.costs {
            projected_cost_points(&states)?
        } else {
            Vec::new()
        };
        // 全区间分位数复用各桶的分布，明细查询已算出的精确分位数不能跨桶合并
        let total = if states.values().any(MetricState::has_exact_percentiles) {
            merge_states(
                self.load_selected(range, filter, None, None, timezone, selection)
                    .await?
                    .into_values(),
            )?
        } else {
            merge_states(states.into_values())?
        };
        Ok((total, trend, projected_costs))
    }

    async fn concurrency(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        granularity: ObservationGranularity,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> StoreResult<Vec<admin_observability::UsageConcurrencyPoint>> {
        filter.validate()?;
        self.require_visible(Some(range))?;
        let boundaries = if granularity == ObservationGranularity::Day {
            calendar_buckets(range, timezone)?
        } else {
            let seconds = granularity.seconds();
            let mut bucket =
                DateTime::from_timestamp(range.start.timestamp().div_euclid(seconds) * seconds, 0)
                    .ok_or_else(|| invalid("invalid concurrency bucket"))?;
            let step = TimeDelta::seconds(seconds);
            let mut boundaries = Vec::new();
            while bucket < range.end {
                boundaries.push(bucket);
                bucket = bucket
                    .checked_add_signed(step)
                    .ok_or_else(|| invalid("invalid next concurrency bucket"))?;
            }
            boundaries
        };
        // 起止时间分别按索引聚合，避免物化完整区间再展开、排序两倍事件
        let mut query = QueryBuilder::<Postgres>::new(
            "with buckets as materialized (select greatest(bucket_start,",
        );
        query
            .push_bind(range.start)
            .push("::timestamptz) as effective_start,least(coalesce(lead(bucket_start) over(order by bucket_start),")
            .push_bind(range.end)
            .push("::timestamptz),")
            .push_bind(range.end)
            .push("::timestamptz) as bucket_end,bucket_start from unnest(")
            .push_bind(boundaries)
            .push("::timestamptz[]) input(bucket_start)), matching as not materialized (
                select mr.started_at,mr.completed_at,mr.outcome from model_request_observations mr
                where coalesce(mr.error_kind, '') <> all(")
            .push_bind(&gateway_core::engine::admission::KeyLimit::ERROR_KINDS[..])
            .push("::text[])");
        push_analytics_filter(&mut query, filter, "mr");
        // 窗口内只处理严格位于两端之间的变化，起点已有并发单独统计
        // completed_at >= started_at 由表约束保证，故窗口内完成的请求一定已开始
        query
            .push("), events as (
                select started_at as occurred_at,count(*) as delta,null::timestamptz as bucket_start
                from matching where started_at > ")
            .push_bind(range.start)
            .push(" and started_at < ")
            .push_bind(range.end)
            .push(" group by started_at
                union all select completed_at,-count(*),null::timestamptz
                from matching where outcome <> 'running' and completed_at > ")
            .push_bind(range.start)
            .push(" and completed_at < ")
            .push_bind(range.end)
            .push(" group by completed_at
                union all select ")
            .push_bind(range.start)
            .push("::timestamptz,count(*),null::timestamptz from matching
                where outcome <> 'running' and completed_at > ")
            .push_bind(range.start)
            .push(" and started_at <= ")
            .push_bind(range.start)
            .push(" union all select ")
            .push_bind(range.start)
            .push("::timestamptz,count(*),null::timestamptz from matching
                where outcome = 'running' and started_at <= ")
            .push_bind(range.start)
            .push(" union all select effective_start,0::bigint,bucket_start from buckets
                union all select ")
            .push_bind(range.end)
            // 同刻事件在同一窗口内累计，只有最后一行到下一时刻的时长为正，避免瞬时伪峰值
            .push("::timestamptz,0::bigint,null::timestamptz order by occurred_at),
                timeline as (
                    select occurred_at,sum(delta) over timeline_order::bigint as concurrency,
                        max(bucket_start) over timeline_order as bucket_start,
                        lead(occurred_at) over timeline_order as next_occurred_at
                    from events
                    window timeline_order as (order by occurred_at rows between unbounded preceding and current row)
                ), per_bucket as (
                    select bucket_start,
                        sum(concurrency*extract(epoch from next_occurred_at-occurred_at)) as active_seconds,
                        max(concurrency) as peak
                    from timeline where next_occurred_at>occurred_at
                    group by bucket_start
                )
                select b.bucket_start,
                    coalesce(t.active_seconds/nullif(extract(epoch from b.bucket_end-b.effective_start),0),0)::float8 as average_concurrency,
                    coalesce(t.peak,0)::bigint as peak_concurrency
                from buckets b left join per_bucket t on t.bucket_start=b.bucket_start
                order by b.bucket_start");
        let rows = query
            .build()
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("aggregate request concurrency", error))?;
        rows.iter()
            .map(|row| {
                Ok(admin_observability::UsageConcurrencyPoint {
                    bucket_start: get(row, "bucket_start")?,
                    average_concurrency: get(row, "average_concurrency")?,
                    peak_concurrency: unsigned(row, "peak_concurrency")?,
                })
            })
            .collect()
    }

    pub async fn diagnostics(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        dimension: DiagnosticDimension,
        limit: u16,
    ) -> StoreResult<DiagnosticsObservation> {
        let limit = ObservabilityPageSize::new(limit)
            .map_err(|_| invalid("invalid diagnostic limit"))?
            .get();
        // 高基数账号和 Key 先合并整个区间的精确计数选 TopN，再读取少量选中组的分布
        let ranked = if matches!(
            dimension,
            DiagnosticDimension::Account | DiagnosticDimension::ApiKey
        ) && matches!(
            metric_collection_for(filter, Some(dimension)),
            Some("account" | "key")
        ) {
            Some(
                self.diagnostic_top_keys(range, filter, dimension, limit)
                    .await?,
            )
        } else {
            None
        };
        let selected_keys = ranked.as_ref().map(|(_, keys)| keys.as_slice());
        let states = self
            .load_selected(
                range,
                filter,
                Some(dimension),
                None,
                Default::default(),
                ReadSelection {
                    distributions: DistributionRead::Full,
                    costs: true,
                    keys: selected_keys,
                    counters: Some(&[
                        "request_count",
                        "success_count",
                        "failure_count",
                        "attempt_count",
                        "total_tokens",
                        "latency_ms_sum",
                        "cancelled_count",
                        "incomplete_count",
                        "caller_error_count",
                        "retry_count",
                        "retried_request_count",
                        "provider_reported_count",
                        "calculated_count",
                        "unavailable_count",
                    ]),
                    distribution_names: Some(&["latency_ms", "first_token_ms"]),
                },
            )
            .await?;
        let total_request_count = if let Some((total, _)) = &ranked {
            *total
        } else {
            states.values().try_fold(0_u64, |sum, state| {
                sum.checked_add(state.count("request_count"))
                    .ok_or_else(|| invalid("analytics counter overflow"))
            })?
        };
        let mut states = states.into_iter().collect::<Vec<_>>();
        states.sort_by(|a, b| {
            b.1.count("request_count")
                .cmp(&a.1.count("request_count"))
                .then(a.0.1.cmp(&b.0.1))
        });
        states.truncate(usize::from(limit));
        let mut observations = Vec::with_capacity(states.len());
        for ((_, key), state) in states {
            let metrics = state.request_metrics()?;
            observations.push(DiagnosticObservation {
                key: key.clone(),
                name: key,
                account_email: None,
                providers: state.providers.iter().cloned().collect(),
                platform_icon: None,
                account_authentication_kind: None,
                account_plan_type: None,
                account_plan_type_display: None,
                request_count: metrics.request_count,
                success_count: metrics.success_count,
                failure_count: metrics.failure_count,
                attempt_count: state.count("attempt_count"),
                total_tokens: metrics.total_tokens,
                average_latency_ms: metrics.latency_sum_ms.checked_div(metrics.latency_count),
                latency_p95_ms: metrics
                    .latency_percentiles
                    .p95_ms
                    .map(|value| value.as_f64().round() as u64),
                first_token_p95_ms: metrics
                    .first_token_latency_percentiles
                    .p95_ms
                    .map(|value| value.as_f64().round() as u64),
                cancelled_count: metrics.cancelled_count,
                incomplete_count: metrics.incomplete_count,
                caller_error_count: metrics.caller_error_count,
                retry_count: state.count("retry_count"),
                retried_request_count: state.count("retried_request_count"),
                cost_coverage: state.coverage(),
                costs: state.costs()?,
            });
        }
        if matches!(
            dimension,
            DiagnosticDimension::Account | DiagnosticDimension::ApiKey
        ) && !observations.is_empty()
        {
            let ids = observations
                .iter()
                .map(|item| item.key.clone())
                .collect::<Vec<_>>();
            let label_scope = host_request_predicate(&filter.scope, "mr");
            let statement = if dimension == DiagnosticDimension::Account {
                format!("select requested.id, coalesce(h.provider_kind, a.provider_kind) as provider_kind,
                        a.platform_icon, h.authentication_kind, h.plan_type, h.plan_type_display,
                        coalesce(h.account_name, h.account_email, requested.id) as name, h.account_email
                 from unnest($1::text[]) requested(id)
                 left join builtin_provider_accounts a on a.id = requested.id
                 left join lateral (
                     select provider_kind, provider_account_authentication_kind_snapshot as authentication_kind,
                            provider_account_plan_type_snapshot as plan_type,
                            provider_account_plan_type_display_snapshot as plan_type_display,
                            nullif(btrim(provider_account_name_snapshot), '') as account_name,
                            nullif(btrim(provider_account_email_snapshot), '') as account_email
                     from model_request_observations mr where provider_account_ref = requested.id and {label_scope}
                     order by started_at desc, id desc limit 1
                 ) h on true")
            } else {
                format!("select requested.id, null::text as provider_kind, null::text as platform_icon,
                        null::text as authentication_kind, null::text as plan_type, null::text as plan_type_display,
                        coalesce(h.client_api_key_name_snapshot, requested.id) as name, null::text as account_email
                 from unnest($1::text[]) requested(id)
                 left join lateral (
                     select client_api_key_name_snapshot from model_request_observations mr
                     where client_api_key_ref = requested.id and {label_scope} order by started_at desc, id desc limit 1
                 ) h on true")
            };
            let labels = sqlx::query(sqlx::AssertSqlSafe(statement))
                .bind(ids)
                .fetch_all(&mut *self.tx)
                .await
                .map_err(|error| postgres_unavailable("read historical analytics labels", error))?;
            for row in labels {
                let id: String = get(&row, "id")?;
                if let Some(item) = observations.iter_mut().find(|item| item.key == id) {
                    item.name = get(&row, "name")?;
                    item.account_email = get(&row, "account_email")?;
                    item.providers = get::<Option<String>>(&row, "provider_kind")?
                        .into_iter()
                        .collect();
                    item.platform_icon = get(&row, "platform_icon")?;
                    item.account_authentication_kind = get(&row, "authentication_kind")?;
                    item.account_plan_type = get(&row, "plan_type")?;
                    item.account_plan_type_display = get(&row, "plan_type_display")?;
                }
            }
        }
        Ok(DiagnosticsObservation {
            total_request_count,
            items: observations,
            analytics: self.metadata(),
        })
    }

    async fn diagnostic_top_keys(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        dimension: DiagnosticDimension,
        limit: u16,
    ) -> StoreResult<(u64, Vec<String>)> {
        filter.validate()?;
        self.require_visible(Some(range))?;
        let (collection, column, reference) = if dimension == DiagnosticDimension::Account {
            (
                "account",
                "provider_account_ref",
                &filter.provider_account_ref,
            )
        } else {
            ("key", "client_api_key_ref", &filter.client_api_key_ref)
        };
        let BucketPlan {
            hours,
            quarters,
            spans,
        } = self.bucket_plan(range, true).await?;
        let (starts, ends): (Vec<_>, Vec<_>) = spans.into_iter().unzip();
        // 日计数只维护内置 TopN，全平台查询仍合并带来源的小时桶
        let (days, hours) = if filter.scope == ProviderScope::Builtin {
            split_complete_buckets(hours, 86400)?
        } else {
            (Vec::new(), hours)
        };
        let mut query = QueryBuilder::<Postgres>::new("with edge_facts as materialized (");
        if starts.is_empty() {
            query.push("select null::text as key,0::bigint as request_count where false");
        } else {
            query.push("select edge.key,sum(edge.request_count)::bigint as request_count from unnest(").push_bind(starts).push("::timestamptz[],").push_bind(ends).push("::timestamptz[]) span(start_at,end_at) cross join lateral (select ")
                .push(format!("coalesce(mr.{column},'') as key,count(*)::bigint as request_count from request_analytics_facts mr where mr.started_at >= span.start_at and mr.started_at < span.end_at"));
            push_unrecovered_request_filter(&mut query, "mr");
            push_analytics_filter(&mut query, filter, "mr");
            push_diagnostic_dimension_filter(&mut query, dimension);
            query.push(format!(
                " group by coalesce(mr.{column},'')) edge group by edge.key"
            ));
        }
        query.push("), contributions as (select key,request_count from edge_facts");
        for (table, column, buckets) in [
            ("request_analytics_1d_counts", "dimension", days),
            ("request_analytics_1h", "dimensions[1]", hours),
            ("request_analytics_15m", "dimensions[1]", quarters),
        ] {
            if buckets.is_empty() {
                continue;
            }
            // 范围扫描可并行合并计数，额外桶集合排除 dirty 与首尾不完整桶
            query.push(format!(" union all select {column} as key,sum(request_count)::bigint as request_count from {table} a where collection in ('account','key') and collection="))
                .push_bind(collection).push(" and schema_version=").push_bind(SCHEMA_VERSION)
                .push(" and histogram_version=").push_bind(HISTOGRAM_VERSION);
            push_summary_buckets(&mut query, &buckets);
            if table != "request_analytics_1d_counts" {
                push_summary_scope(&mut query, collection, &filter.scope)?;
            }
            if let Some(outcome) = &filter.outcome {
                query.push(" and outcome=").push_bind(outcome);
            }
            if let Some(reference) = reference {
                query.push(format!(" and {column}=")).push_bind(reference);
            }
            query.push(format!(" group by {column}"));
        }
        if filter.outcome.is_none() {
            // 贡献也在数据库内参与 TopN，避免有补录时退回加载全部账号或 Key
            let index = if dimension == DiagnosticDimension::Account {
                3
            } else {
                4
            };
            query.push(format!(" union all select dimensions[{index}] as key,coalesce((counts->>'request_count')::bigint,0) as request_count from request_analytics_1h where collection='usage_contribution' and dimensions[{index}]<>'' and bucket_start >= "))
                .push_bind(range.start).push(" and bucket_start < ").push_bind(range.end);
            contributions::push_contribution_scope(&mut query, &filter.scope);
            if let Some(reference) = reference {
                query
                    .push(format!(" and dimensions[{index}]="))
                    .push_bind(reference);
            }
        }
        query.push("), grouped as (select key,sum(request_count)::bigint as request_count from contributions group by key) select key,request_count,sum(request_count) over()::bigint as total_request_count from grouped order by request_count desc,");
        if dimension == DiagnosticDimension::Account {
            query.push("coalesce(nullif(key,''),'unrouted')");
        } else {
            query.push("key");
        }
        query.push(" limit ").push_bind(i64::from(limit));
        let rows = query
            .build()
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("rank full-range analytics groups", error))?;
        let total = rows
            .first()
            .map(|row| unsigned(row, "total_request_count"))
            .transpose()?
            .unwrap_or_default();
        let keys = rows
            .iter()
            .map(|row| get(row, "key"))
            .collect::<StoreResult<Vec<String>>>()?;
        Ok((total, keys))
    }

    pub(super) async fn bucket_plan(
        &mut self,
        range: ObservabilityRange,
        use_hourly: bool,
    ) -> StoreResult<BucketPlan> {
        let dirty = self.dirty_buckets(range).await?;
        BucketPlan::for_range(range, use_hourly, &dirty)
    }

    pub(super) async fn dirty_buckets(
        &mut self,
        range: ObservabilityRange,
    ) -> StoreResult<Vec<DateTime<Utc>>> {
        let (start, end) = complete_quarters(range)?;
        if start >= end {
            return Ok(Vec::new());
        }
        sqlx::query_scalar("select bucket_start from request_analytics_pending_buckets where bucket_start >= $1 and bucket_start < $2 order by bucket_start")
            .bind(start)
            .bind(end)
            .fetch_all(&mut *self.tx)
            .await
            .map_err(|error| postgres_unavailable("plan bounded analytics fact spans", error))
    }

    async fn load_selected(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        dimension: Option<DiagnosticDimension>,
        granularity: Option<ObservationGranularity>,
        timezone: gateway_core::time::DeploymentTimeZone,
        selection: ReadSelection<'_>,
    ) -> StoreResult<BTreeMap<(DateTime<Utc>, String), MetricState>> {
        let mut states = self
            .load_native_selected(range, filter, dimension, granularity, timezone, selection)
            .await?;
        self.merge_contributions(
            super::contributions::ContributionQuery {
                range,
                filter,
                dimension,
                granularity,
                timezone,
                account_models: None,
                selection,
            },
            &mut states,
        )
        .await?;
        Ok(states)
    }

    async fn load_native_selected(
        &mut self,
        range: ObservabilityRange,
        filter: &UsageRecordFilter,
        dimension: Option<DiagnosticDimension>,
        granularity: Option<ObservationGranularity>,
        timezone: gateway_core::time::DeploymentTimeZone,
        selection: ReadSelection<'_>,
    ) -> StoreResult<BTreeMap<(DateTime<Utc>, String), MetricState>> {
        let ReadSelection {
            distributions,
            costs: read_costs,
            keys: selected_keys,
            counters,
            distribution_names,
        } = selection;
        let read_distributions = !matches!(distributions, DistributionRead::None);
        filter.validate()?;
        self.require_visible(Some(range))?;
        let model_providers = dimension == Some(DiagnosticDimension::Model);
        let selected = metric_collection_for(filter, dimension);
        let boundaries = if granularity == Some(ObservationGranularity::Day) {
            Some(calendar_buckets(range, timezone)?)
        } else {
            None
        };
        // 非整桶日界和短区间不能用完整桶替代，统一在窄事实上执行精确口径
        let selected = if boundaries.as_ref().is_some_and(|values| {
            values
                .iter()
                .any(|value| value.timestamp().rem_euclid(900) != 0)
        }) {
            None
        } else {
            selected
        };
        let mut result = BTreeMap::<(DateTime<Utc>, String), MetricState>::new();
        let spans = if let Some(collection) = selected {
            self.approximate |= read_distributions;
            let use_hourly = granularity != Some(ObservationGranularity::FifteenMinutes)
                && boundaries.as_ref().is_none_or(|values| {
                    values
                        .iter()
                        .all(|value| value.timestamp().rem_euclid(3600) == 0)
                });
            let BucketPlan {
                hours,
                quarters,
                spans,
            } = self.bucket_plan(range, use_hourly).await?;
            for (table, buckets) in [
                ("request_analytics_1h", hours),
                ("request_analytics_15m", quarters),
            ] {
                if buckets.is_empty() {
                    continue;
                }
                let mut query =
                    QueryBuilder::<Postgres>::new("with matching as not materialized (select ");
                aggregate::push_output_bucket(
                    &mut query,
                    "bucket_start",
                    range,
                    granularity,
                    boundaries.as_deref(),
                );
                let name = aggregate::summary_dimension_sql(collection, dimension);
                let costs = if read_costs {
                    "costs"
                } else {
                    "'{}'::jsonb as costs"
                };
                let distribution_sql = if read_distributions {
                    "distributions"
                } else {
                    "'{}'::jsonb as distributions"
                };
                let provider = if model_providers {
                    format!(
                        "{} as provider_kind,",
                        aggregate::summary_provider_column(collection)
                    )
                } else {
                    String::new()
                };
                query.push(format!(" as output_bucket,{name} as name,{provider}outcome,counts,{costs},{distribution_sql},last_used_at from {table} a where collection="))
                    .push_bind(collection).push(" and schema_version=").push_bind(SCHEMA_VERSION)
                    .push(" and histogram_version=").push_bind(HISTOGRAM_VERSION);
                push_summary_buckets(&mut query, &buckets);
                push_collection_filter(&mut query, collection, filter)?;
                if let Some(keys) = selected_keys {
                    query
                        .push(" and dimensions[1]=any(")
                        .push_bind(keys)
                        .push(")");
                }
                if matches!(
                    dimension,
                    Some(
                        DiagnosticDimension::Model
                            | DiagnosticDimension::Status
                            | DiagnosticDimension::Failure
                    )
                ) {
                    query.push(format!(" and ({name})<>''"));
                }
                query.push(")");
                aggregate::push_summary_aggregation(
                    &mut query,
                    distributions,
                    read_costs,
                    counters,
                    distribution_names,
                    model_providers,
                );
                let mut rows = query.build().fetch(&mut *self.tx);
                while let Some(row) = rows
                    .try_next()
                    .await
                    .map_err(|error| postgres_unavailable("merge analytics summaries", error))?
                {
                    let bucket = get(&row, "bucket_start")?;
                    let name = get(&row, "name")?;
                    let mut state = MetricState::decode(&row)?;
                    if model_providers {
                        state.providers =
                            get::<Vec<String>>(&row, "providers")?.into_iter().collect();
                    }
                    result.entry((bucket, name)).or_default().merge(&state)?;
                }
            }
            spans
        } else {
            vec![(range.start, range.end)]
        };
        if spans.is_empty() {
            return Ok(result);
        }
        // 单段直接绑定边界，多个互斥区间用索引读取，所有统计都在数据库内完成
        let single_span = spans.len() == 1;
        let mut query = QueryBuilder::<Postgres>::new("with matching as not materialized (");
        if !single_span {
            let (starts, ends): (Vec<_>, Vec<_>) = spans.iter().copied().unzip();
            query
                .push("select fact.* from unnest(")
                .push_bind(starts)
                .push("::timestamptz[],")
                .push_bind(ends)
                .push("::timestamptz[]) span(start_at,end_at) cross join lateral (");
        }
        query.push(format!(
            "select mr.*,coalesce(({}),false) as is_completed_usage,",
            completed_usage_fact_predicate("mr")
        ));
        aggregate::push_output_bucket(
            &mut query,
            "mr.started_at",
            range,
            granularity,
            boundaries.as_deref(),
        );
        query.push(format!(
            " as output_bucket,{} as name from request_analytics_facts mr where ",
            aggregate::fact_dimension_sql(dimension)
        ));
        if single_span {
            query
                .push("mr.started_at >= ")
                .push_bind(spans[0].0)
                .push(" and mr.started_at < ")
                .push_bind(spans[0].1);
        } else {
            query.push("mr.started_at >= span.start_at and mr.started_at < span.end_at");
        }
        push_unrecovered_request_filter(&mut query, "mr");
        push_analytics_filter(&mut query, filter, "mr");
        if let Some(dimension) = dimension {
            push_diagnostic_dimension_filter(&mut query, dimension);
        }
        if let Some(keys) = selected_keys {
            let column = if dimension == Some(DiagnosticDimension::Account) {
                "provider_account_ref"
            } else {
                "client_api_key_ref"
            };
            query
                .push(format!(" and (mr.{column}=any("))
                .push_bind(keys)
                .push(")");
            if keys.iter().any(String::is_empty) {
                query.push(format!(" or mr.{column} is null"));
            }
            query.push(")");
        }
        if !single_span {
            // 保留逐区间的参数化索引扫描，避免展开 LATERAL 后全表读取再过滤
            // OFFSET 0 不限制返回行数
            query.push(" offset 0) fact");
        }
        query.push(")");
        let exact = selected.is_none();
        aggregate::push_fact_aggregation_selected(
            &mut query,
            exact,
            read_costs,
            distributions,
            counters,
            distribution_names,
            model_providers,
        );
        let mut rows = query.build().fetch(&mut *self.tx);
        while let Some(row) = rows
            .try_next()
            .await
            .map_err(|error| postgres_unavailable("aggregate analytics facts", error))?
        {
            let key = (get(&row, "bucket_start")?, get(&row, "name")?);
            let mut state = MetricState::decode_aggregate(
                &row,
                exact && matches!(distributions, DistributionRead::Full),
            )?;
            if model_providers {
                state.providers = get::<Vec<String>>(&row, "providers")?.into_iter().collect();
            }
            if exact {
                result.insert(key, state);
            } else {
                result.entry(key).or_default().merge(&state)?;
            }
        }
        Ok(result)
    }
}

fn complete_quarters(range: ObservabilityRange) -> StoreResult<(DateTime<Utc>, DateTime<Utc>)> {
    let first = bucket_for(range.start, 900)?;
    let complete_start = if first == range.start {
        first
    } else {
        first
            .checked_add_signed(TimeDelta::minutes(15))
            .unwrap_or(range.end)
    };
    let complete_end = bucket_for(range.end, 900)?;
    Ok((complete_start, complete_end))
}

impl BucketPlan {
    pub(super) fn for_range(
        range: ObservabilityRange,
        use_hourly: bool,
        dirty: &[DateTime<Utc>],
    ) -> StoreResult<Self> {
        // 汇总区间取事实区间的补集，避免数据库时间精度截断使两者重叠
        let (complete_start, complete_end) = complete_quarters(range)?;
        // 同一快照下的多个窗口共享有序待重建桶，只取本窗口内的完整桶
        let left = dirty.partition_point(|start| *start < complete_start);
        let right = dirty.partition_point(|start| *start < complete_end);
        let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
        let mut add_span = |start, end| {
            if start >= end {
                return;
            }
            if let Some(previous) = spans.last_mut()
                && previous.1 == start
            {
                previous.1 = end;
            } else {
                spans.push((start, end));
            }
        };
        add_span(range.start, complete_start.min(range.end));
        if left < right {
            for &start in &dirty[left..right] {
                add_span(start, start + TimeDelta::minutes(15));
            }
        }
        add_span(complete_end.max(complete_start), range.end);
        let mut clean = Vec::new();
        let mut cursor = range.start;
        for (start, end) in spans.iter().copied().chain([(range.end, range.end)]) {
            if cursor < start {
                clean.push(ObservabilityRange {
                    start: cursor,
                    end: start,
                });
            }
            cursor = end;
        }
        let (hours, quarters) = if use_hourly {
            split_complete_buckets(clean, 3600)?
        } else {
            (Vec::new(), clean)
        };
        Ok(BucketPlan {
            hours,
            quarters,
            spans,
        })
    }
}

// 只按边界切分连续区间，超长保留期也不逐刻钟展开
fn split_complete_buckets(
    ranges: Vec<ObservabilityRange>,
    seconds: i64,
) -> StoreResult<(Vec<ObservabilityRange>, Vec<ObservabilityRange>)> {
    let mut full = Vec::new();
    let mut edges = Vec::new();
    let width = TimeDelta::seconds(seconds);
    for range in ranges {
        if range.end - range.start < width {
            edges.push(range);
            continue;
        }
        let mut start = bucket_for(range.start, seconds)?;
        if start < range.start {
            start += width;
        }
        let end = bucket_for(range.end, seconds)?;
        if start >= end {
            edges.push(range);
            continue;
        }
        if range.start < start {
            edges.push(ObservabilityRange {
                start: range.start,
                end: start,
            });
        }
        full.push(ObservabilityRange { start, end });
        if end < range.end {
            edges.push(ObservabilityRange {
                start: end,
                end: range.end,
            });
        }
    }
    Ok((full, edges))
}

pub(super) fn summary_boundaries(ranges: &[ObservabilityRange]) -> Vec<DateTime<Utc>> {
    ranges.iter().flat_map(|r| [r.start, r.end]).collect()
}

pub(super) fn push_summary_buckets(
    query: &mut QueryBuilder<Postgres>,
    ranges: &[ObservabilityRange],
) {
    let (Some(first), Some(last)) = (ranges.first(), ranges.last()) else {
        query.push(" and false");
        return;
    };
    // 只有首尾两段时分别走范围索引，避免为了几个边缘桶扫描中间的完整历史
    if ranges.len() == 2 {
        query
            .push(" and ((bucket_start >= ")
            .push_bind(first.start)
            .push(" and bucket_start < ")
            .push_bind(first.end)
            .push(") or (bucket_start >= ")
            .push_bind(last.start)
            .push(" and bucket_start < ")
            .push_bind(last.end)
            .push("))");
        return;
    }
    query
        .push(" and bucket_start >= ")
        .push_bind(first.start)
        .push(" and bucket_start < ")
        .push_bind(last.end);
    // 首尾保留索引范围条件，多个区间按有序起止边界二分，奇数位置在左闭右开区间内
    if ranges.len() > 1 {
        query
            .push(" and width_bucket(bucket_start,")
            .push_bind(summary_boundaries(ranges))
            .push("::timestamptz[]) % 2 = 1");
    }
}

fn projected_cost_points(
    states: &BTreeMap<(DateTime<Utc>, String), MetricState>,
) -> StoreResult<Vec<admin_observability::UsageProjectedCostPoint>> {
    states
        .iter()
        .map(|((bucket_start, _), state)| {
            Ok(admin_observability::UsageProjectedCostPoint {
                bucket_start: *bucket_start,
                standard_amount: state.projected_cost("standard_usd")?,
                no_cache_amount: state.projected_cost("no_cache_usd")?,
            })
        })
        .collect()
}

fn metric_points(
    range: ObservabilityRange,
    granularity: ObservationGranularity,
    timezone: gateway_core::time::DeploymentTimeZone,
    states: &BTreeMap<(DateTime<Utc>, String), MetricState>,
    include_costs: bool,
) -> StoreResult<Vec<RequestMetricPoint>> {
    let mut points = BTreeMap::new();
    for ((bucket, _), state) in states {
        points.insert(
            *bucket,
            RequestMetricPoint {
                bucket_start: *bucket,
                granularity,
                metrics: state.request_metrics()?,
                cost_coverage: state.coverage(),
                costs: if include_costs {
                    state.costs()?
                } else {
                    Vec::new()
                },
            },
        );
    }
    fill_metric_gaps(range, granularity, points, timezone)
}

fn merge_states(states: impl Iterator<Item = MetricState>) -> StoreResult<MetricState> {
    let mut result: Option<MetricState> = None;
    for state in states {
        if let Some(total) = &mut result {
            total.merge(&state)?;
        } else {
            result = Some(state);
        }
    }
    Ok(result.unwrap_or_default())
}

fn metric_collection_for(
    filter: &UsageRecordFilter,
    dimension: Option<DiagnosticDimension>,
) -> Option<&'static str> {
    // 模型包含筛选仅在分页计数复用精确汇总，统计分布保持原有的事实读取口径
    if filter.model_contains.is_some() {
        return None;
    }
    collection_for(filter, dimension)
}

pub(super) fn collection_for(
    filter: &UsageRecordFilter,
    dimension: Option<DiagnosticDimension>,
) -> Option<&'static str> {
    if filter.request_id.is_some()
        || filter.attempt_index.is_some()
        || filter.response_id.is_some()
        || filter.upstream_request_id.is_some()
        || filter.needs_observation_text()
    {
        return None;
    }
    let mut required = BTreeSet::new();
    if filter.provider_kind.is_some() || filter.model.is_some() || filter.model_contains.is_some() {
        required.insert("provider_model");
    }
    if filter.provider_account_ref.is_some() {
        required.insert("account");
    }
    if filter.client_api_key_ref.is_some() {
        required.insert("key");
    }
    if filter.operation.is_some() {
        required.insert("operation");
    }
    if filter.transport.is_some() {
        required.insert("transport");
    }
    if filter.status_code.is_some() {
        required.insert("status");
    }
    if let Some(dimension) = dimension {
        required.insert(match dimension {
            DiagnosticDimension::Provider | DiagnosticDimension::Model => "provider_model",
            DiagnosticDimension::Account => "account",
            DiagnosticDimension::ApiKey => "key",
            DiagnosticDimension::Transport => "transport",
            DiagnosticDimension::Failure => "failure",
            DiagnosticDimension::Status => "status",
        });
    }
    if required.len() == 2 && required.contains("provider_model") && required.contains("account") {
        Some("account_model")
    } else if required.len() == 2 && required.contains("provider_model") && required.contains("key")
    {
        Some("key_model")
    } else if required.len() > 1 {
        None
    } else {
        Some(required.first().copied().unwrap_or("global"))
    }
}

pub(crate) fn push_analytics_filter(
    query: &mut QueryBuilder<Postgres>,
    filter: &UsageRecordFilter,
    alias: &str,
) {
    let mut typed = filter.clone();
    let text = UsageRecordFilter {
        scope: typed.scope.clone(),
        client_api_key_name: typed.client_api_key_name.take(),
        provider_account_search: typed.provider_account_search.take(),
        search: typed.search.take(),
        ..Default::default()
    };
    push_usage_filter(query, &typed, alias);
    if text.needs_observation_text() {
        query.push(format!(" and exists(select 1 from model_request_observations searched where searched.id={alias}.id"));
        push_usage_filter(query, &text, "searched");
        query.push(")");
    }
}

pub(super) fn model_positions(collection: &str) -> (usize, usize) {
    match collection {
        "account_model" | "key_model" => (3, 4),
        _ => (2, 3),
    }
}

pub(super) fn push_summary_scope(
    query: &mut QueryBuilder<Postgres>,
    collection: &str,
    scope: &ProviderScope,
) -> StoreResult<()> {
    if *scope == ProviderScope::Builtin {
        let dimensions = worker::collection_columns(collection)?.len();
        query.push(format!(" and cardinality(dimensions)={dimensions}"));
    }
    Ok(())
}

pub(super) fn push_collection_filter(
    query: &mut QueryBuilder<Postgres>,
    collection: &str,
    filter: &UsageRecordFilter,
) -> StoreResult<()> {
    push_summary_scope(query, collection, &filter.scope)?;
    let (dimension_filter, either_filter, either_positions) = match collection {
        "provider_model" => (
            filter.provider_kind.clone(),
            filter.model.clone(),
            model_positions(collection),
        ),
        "account_model" => (
            filter.provider_account_ref.clone(),
            filter.model.clone(),
            model_positions(collection),
        ),
        "key_model" => (
            filter.client_api_key_ref.clone(),
            filter.model.clone(),
            model_positions(collection),
        ),
        "account" => (filter.provider_account_ref.clone(), None, (1, 2)),
        "key" => (filter.client_api_key_ref.clone(), None, (1, 2)),
        "operation" => (filter.operation.clone(), None, (1, 2)),
        "transport" => (None, filter.transport.clone(), (1, 2)),
        "status" => (
            None,
            filter.status_code.map(|value| value.to_string()),
            (1, 2),
        ),
        _ => (None, None, (1, 2)),
    };
    // 可选筛选仅在有值时生成谓词，保留维度与时间索引的选择空间
    if let Some(outcome) = &filter.outcome {
        query.push(" and outcome=").push_bind(outcome);
    }
    if let Some(value) = dimension_filter {
        query.push(" and dimensions[1]=").push_bind(value);
    }
    if matches!(collection, "account_model" | "key_model")
        && let Some(provider) = &filter.provider_kind
    {
        query.push(" and dimensions[2]=").push_bind(provider);
    }
    if let Some(value) = either_filter {
        query
            .push(format!(" and (dimensions[{}]=", either_positions.0))
            .push_bind(value.clone())
            .push(format!(" or dimensions[{}]=", either_positions.1))
            .push_bind(value)
            .push(")");
    }
    if let Some(value) = &filter.model_contains {
        push_either_contains(
            query,
            &format!("dimensions[{}]", either_positions.0),
            &format!("dimensions[{}]", either_positions.1),
            value,
        );
    }
    Ok(())
}
