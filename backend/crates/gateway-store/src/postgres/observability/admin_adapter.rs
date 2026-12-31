//! Pg 观测查询与 Admin 观测端口适配

use std::sync::Arc;

use gateway_admin::ports::store::AccountRuntimeStore;

use super::*;
use crate::{postgres::load_account_statuses, redis::ACCOUNT_STATE_READ_CONCURRENCY};

#[derive(Clone)]
pub struct PgObservabilityRepository {
    timezone: gateway_core::time::DeploymentTimeZone,
    pool: PgPool,
    account_runtime: Option<Arc<dyn AccountRuntimeStore>>,
    query_budget: ObservabilityQueryBudget,
}

impl PgObservabilityRepository {
    #[must_use]
    pub fn new(
        pool: PgPool,
        account_runtime: Option<Arc<dyn AccountRuntimeStore>>,
        query_budget: ObservabilityQueryBudget,
    ) -> Self {
        Self {
            timezone: Default::default(),
            pool,
            account_runtime,
            query_budget,
        }
    }

    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.timezone = timezone;
        self
    }

    async fn account_status_snapshot(
        &self,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<admin_observability::DashboardAccountPool> {
        let accounts = self
            .query_budget
            .run(
                &self.pool,
                "load dashboard provider accounts",
                |mut connection| async move { load_account_statuses(&mut *connection).await },
            )
            .await?;
        let mut pool = admin_observability::DashboardAccountPool::default();
        let mut accounts = accounts.into_iter();
        let now = observed_at.into();
        while !accounts.as_slice().is_empty() {
            let runtime = if let Some(store) = &self.account_runtime {
                let ids = accounts
                    .as_slice()
                    .iter()
                    .take(ACCOUNT_STATE_READ_CONCURRENCY)
                    .map(|account| account.id.clone())
                    .collect::<Vec<_>>();
                // 冷却属于可丢失观测，读取失败时仍可展示持久状态，租约占用保持未知
                store.account_runtime(&ids).await.unwrap_or_default()
            } else {
                Default::default()
            };
            for account in accounts.by_ref().take(ACCOUNT_STATE_READ_CONCURRENCY) {
                pool.observe(account, &runtime, now);
            }
        }
        Ok(pool)
    }
}

/// `gateway-admin` 观测端口的 PostgreSQL adapter
///
/// SQL 查询与内部投影继续由 [`PgObservabilityRepository`] 唯一拥有；本类型只负责
/// Admin UTC 领域模型与持久化投影之间的无格式化转换
#[derive(Clone)]
pub struct PgAdminObservabilityStore {
    repository: PgObservabilityRepository,
}

impl PgAdminObservabilityStore {
    #[must_use]
    pub fn new(
        pool: PgPool,
        account_runtime: Option<Arc<dyn AccountRuntimeStore>>,
        query_budget: ObservabilityQueryBudget,
    ) -> Self {
        Self {
            repository: PgObservabilityRepository::new(pool, account_runtime, query_budget),
        }
    }
    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.repository = self.repository.with_timezone(timezone);
        self
    }
}

impl PgObservabilityRepository {
    pub async fn dashboard_summary(
        &self,
        query: admin_observability::DashboardQuery,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<DashboardObservation> {
        let range = store_range(query.range)?;
        let yesterday_range = store_range(query.yesterday_range)?;
        let account_usage_query = ProviderAccountUsageQuery::recent(range, query.account_limit)?
            .with_hourly_request_buckets()?;
        let recent_query = UsageRecordQuery {
            status: Default::default(),
            range,
            filter: store_usage_filter(query.recent_request_filter),
            current_page: 1,
            page_size: ObservabilityPageSize::new(query.recent_request_limit)
                .map_err(|_| invalid("invalid dashboard page size"))?,
        };
        let (totals, yesterday, requests, trend, analytics, account_usage) = self
            .query_budget
            .run(
                &self.pool,
                "load dashboard analytics",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let totals = snapshot.totals().await?;
                    let yesterday = snapshot.dashboard_card_metrics(yesterday_range).await?;
                    let (requests, trend) = snapshot
                        .dashboard_metrics(range, query.granularity, self.timezone)
                        .await?;
                    let account_usage =
                        provider_account_usage(&mut snapshot, account_usage_query).await?;
                    let metadata = snapshot.metadata();
                    snapshot.finish().await?;
                    Ok((totals, yesterday, requests, trend, metadata, account_usage))
                },
            )
            .await?;
        let accounts = self.account_status_snapshot(observed_at).await?;
        let recent_requests = self
            .query_budget
            .run(
                &self.pool,
                "load dashboard recent requests",
                |mut connection| async move {
                    list_usage_record_items(&mut *connection, &recent_query, None).await
                },
            )
            .await?;
        Ok(DashboardObservation {
            analytics,
            range,
            totals,
            requests,
            yesterday,
            provider_accounts: accounts.metrics,
            runtime_slots: accounts.slots,
            trend,
            account_usage,
            recent_requests,
        })
    }

    pub async fn dashboard_trend(
        &self,
        range: ObservabilityRange,
        granularity: admin_observability::Granularity,
    ) -> StoreResult<Vec<RequestMetricPoint>> {
        self.query_budget
            .run(
                &self.pool,
                "load dashboard analytics trend",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let points = snapshot
                        .trend(
                            range,
                            &UsageRecordFilter::default(),
                            granularity,
                            self.timezone,
                            false,
                        )
                        .await?;
                    snapshot.finish().await?;
                    Ok(points)
                },
            )
            .await
    }

    pub async fn usage_trend(
        &self,
        range: ObservabilityRange,
        filter: UsageRecordFilter,
        granularity: admin_observability::Granularity,
    ) -> StoreResult<Vec<RequestMetricPoint>> {
        self.query_budget
            .run(
                &self.pool,
                "load analytics trend",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let points = snapshot
                        .trend(range, &filter, granularity, self.timezone, true)
                        .await?;
                    snapshot.finish().await?;
                    Ok(points)
                },
            )
            .await
    }

    pub async fn usage_insights_observation(
        &self,
        range: ObservabilityRange,
        filter: UsageRecordFilter,
        granularity: admin_observability::Granularity,
        include_concurrency: bool,
    ) -> StoreResult<admin_observability::UsageInsightsObservation> {
        self.query_budget
            .run(
                &self.pool,
                "load usage insights snapshot",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let (mut overview, trend, costs, concurrency) = snapshot
                        .insights(
                            range,
                            &filter,
                            granularity,
                            self.timezone,
                            include_concurrency,
                        )
                        .await?;
                    overview.analytics = snapshot.metadata();
                    snapshot.finish().await?;
                    Ok(admin_observability::UsageInsightsObservation {
                        overview: admin_usage_overview(overview),
                        trend: trend.into_iter().map(admin_request_metric_point).collect(),
                        costs,
                        concurrency,
                    })
                },
            )
            .await
    }

    pub async fn usage_metric_observation(
        &self,
        range: ObservabilityRange,
        filter: UsageRecordFilter,
        granularity: admin_observability::Granularity,
        metric: admin_observability::UsageInsightMetric,
    ) -> StoreResult<admin_observability::UsageInsightsObservation> {
        self.query_budget
            .run(
                &self.pool,
                "load usage metric snapshot",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let mut observation = snapshot
                        .metric(range, &filter, granularity, self.timezone, metric)
                        .await?;
                    observation.overview.analytics = snapshot.metadata();
                    snapshot.finish().await?;
                    Ok(observation)
                },
            )
            .await
    }

    pub async fn provider_account_usage(
        &self,
        query: ProviderAccountUsageQuery,
    ) -> StoreResult<Vec<ProviderAccountUsageObservation>> {
        self.query_budget
            .run(
                &self.pool,
                "load provider account usage",
                |mut connection| async move {
                    let mut snapshot =
                        analytics::AnalyticsSnapshot::new_for_accounts(&mut connection).await?;
                    let usage = provider_account_usage(&mut snapshot, query).await?;
                    snapshot.finish().await?;
                    Ok(usage)
                },
            )
            .await
    }

    pub async fn list_usage_records(
        &self,
        query: UsageRecordQuery,
    ) -> StoreResult<UsageRecordPage> {
        self.query_budget
            .run(
                &self.pool,
                "list usage records",
                |mut connection| async move { list_usage_records(&mut connection, query).await },
            )
            .await
    }

    pub async fn usage_record_detail(&self, request_id: &str) -> StoreResult<UsageRecordDetail> {
        self.scoped_usage_record_detail(request_id, &ProviderScope::Builtin)
            .await
    }

    async fn scoped_usage_record_detail(
        &self,
        request_id: &str,
        scope: &ProviderScope,
    ) -> StoreResult<UsageRecordDetail> {
        self.query_budget
            .run(
                &self.pool,
                "load usage record detail",
                |mut connection| async move {
                    usage_record_detail(&mut connection, request_id, scope).await
                },
            )
            .await
    }

    pub async fn usage_summary(
        &self,
        range: ObservabilityRange,
        filter: UsageRecordFilter,
    ) -> StoreResult<UsageSummaryObservation> {
        self.query_budget
            .run(
                &self.pool,
                "load usage analytics",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let summary = snapshot.summary(range, &filter).await?;
                    snapshot.finish().await?;
                    Ok(summary)
                },
            )
            .await
    }

    pub async fn usage_diagnostics(
        &self,
        range: ObservabilityRange,
        filter: UsageRecordFilter,
        dimension: DiagnosticDimension,
        limit: u16,
    ) -> StoreResult<DiagnosticsObservation> {
        self.query_budget
            .run(
                &self.pool,
                "load analytics diagnostics",
                |mut connection| async move {
                    let mut snapshot = analytics::AnalyticsSnapshot::new(&mut connection).await?;
                    let observation = snapshot
                        .diagnostics(range, &filter, dimension, limit)
                        .await?;
                    snapshot.finish().await?;
                    Ok(observation)
                },
            )
            .await
    }

    pub async fn list_ops_errors(&self, query: OpsErrorQuery) -> StoreResult<OpsErrorPage> {
        self.query_budget
            .run(&self.pool, "list ops errors", |mut connection| async move {
                list_ops_errors(&mut connection, query).await
            })
            .await
    }
}

#[async_trait]
impl AdminObservabilityStore for PgAdminObservabilityStore {
    async fn diagnostic_errors(
        &self,
        target: &gateway_admin::model::diagnostics::DiagnosticTarget,
        scope: &gateway_admin::model::usage_data::ProviderScope,
        limit: u16,
    ) -> AdminStoreResult<Vec<admin_observability::OpsError>> {
        let target = target.clone();
        self.repository
            .query_budget
            .run(
                &self.repository.pool,
                "export diagnostic errors",
                |mut connection| async move {
                    diagnostic_errors(&mut connection, &target, scope, limit).await
                },
            )
            .await
            .map_err(observability_error)
    }

    fn query_timeout(&self) -> std::time::Duration {
        self.repository.query_budget.query_timeout()
    }

    async fn analytics_cache_generation(&self) -> AdminStoreResult<u64> {
        self.repository
            .query_budget
            .run(
                &self.repository.pool,
                "read analytics cache generation",
                |mut connection| async move {
                    let generation: i64 = sqlx::query_scalar(
                        "select generation from request_analytics_build_state where singleton",
                    )
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(|error| {
                        postgres_unavailable("read analytics cache generation", error)
                    })?;
                    u64::try_from(generation).map_err(|_| invalid("invalid analytics generation"))
                },
            )
            .await
            .map_err(observability_error)
    }

    async fn dashboard_summary(
        &self,
        query: admin_observability::DashboardQuery,
        observed_at: DateTime<Utc>,
    ) -> AdminStoreResult<admin_observability::DashboardObservation> {
        let observation = self
            .repository
            .dashboard_summary(query, observed_at)
            .await
            .map_err(observability_error)?;
        Ok(admin_dashboard_observation(observation))
    }

    async fn dashboard_trend(
        &self,
        range: admin_observability::TimeRange,
        granularity: admin_observability::Granularity,
    ) -> AdminStoreResult<Vec<admin_observability::RequestMetricPoint>> {
        Ok(self
            .repository
            .dashboard_trend(
                store_range(range).map_err(observability_error)?,
                granularity,
            )
            .await
            .map_err(observability_error)?
            .into_iter()
            .map(admin_request_metric_point)
            .collect())
    }

    async fn client_key_statistics(
        &self,
        range: admin_observability::TimeRange,
        id: &gateway_core::policy::ClientApiKeyId,
        query: admin_observability::KeyUsageMetric,
    ) -> AdminStoreResult<admin_observability::KeyStatisticsOverview> {
        let range = store_range(range).map_err(observability_error)?;
        let timezone = self.repository.timezone;
        self.repository
            .query_budget
            .run(
                &self.repository.pool,
                "load key usage statistics",
                |mut connection| async move {
                    let mut snapshot = AnalyticsSnapshot::new(&mut connection).await?;
                    let result = snapshot
                        .client_key_statistics(range, id.as_str(), timezone, query)
                        .await?;
                    snapshot.finish().await?;
                    Ok(result)
                },
            )
            .await
            .map_err(observability_error)
    }

    async fn client_key_models(
        &self,
        range: admin_observability::TimeRange,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Vec<admin_observability::KeyModelRow>> {
        let range = store_range(range).map_err(observability_error)?;
        let timezone = self.repository.timezone;
        self.repository
            .query_budget
            .run(
                &self.repository.pool,
                "load key usage statistics",
                |mut connection| async move {
                    let mut snapshot = AnalyticsSnapshot::new(&mut connection).await?;
                    let result = snapshot
                        .client_key_models(range, id.as_str(), timezone)
                        .await?;
                    snapshot.finish().await?;
                    Ok(result)
                },
            )
            .await
            .map_err(observability_error)
    }

    async fn usage_trend(
        &self,
        range: admin_observability::TimeRange,
        filter: admin_observability::UsageFilter,
        granularity: admin_observability::Granularity,
    ) -> AdminStoreResult<Vec<admin_observability::RequestMetricPoint>> {
        Ok(self
            .repository
            .usage_trend(
                store_range(range).map_err(observability_error)?,
                store_usage_filter(filter),
                granularity,
            )
            .await
            .map_err(observability_error)?
            .into_iter()
            .map(admin_request_metric_point)
            .collect())
    }

    async fn usage_insights_observation(
        &self,
        range: admin_observability::TimeRange,
        filter: admin_observability::UsageFilter,
        granularity: admin_observability::Granularity,
        include_concurrency: bool,
    ) -> AdminStoreResult<admin_observability::UsageInsightsObservation> {
        self.repository
            .usage_insights_observation(
                store_range(range).map_err(observability_error)?,
                store_usage_filter(filter),
                granularity,
                include_concurrency,
            )
            .await
            .map_err(observability_error)
    }

    async fn usage_metric_observation(
        &self,
        range: admin_observability::TimeRange,
        filter: admin_observability::UsageFilter,
        granularity: admin_observability::Granularity,
        metric: admin_observability::UsageInsightMetric,
    ) -> AdminStoreResult<admin_observability::UsageInsightsObservation> {
        self.repository
            .usage_metric_observation(
                store_range(range).map_err(observability_error)?,
                store_usage_filter(filter),
                granularity,
                metric,
            )
            .await
            .map_err(observability_error)
    }

    async fn list_usage_records(
        &self,
        query: admin_observability::UsageQuery,
    ) -> AdminStoreResult<admin_observability::UsagePage> {
        let page = self
            .repository
            .list_usage_records(store_usage_query(query)?)
            .await
            .map_err(observability_error)?;
        Ok(page)
    }

    async fn usage_record_detail(
        &self,
        request_id: &str,
        scope: &gateway_admin::model::usage_data::ProviderScope,
    ) -> AdminStoreResult<admin_observability::UsageDetail> {
        let detail = self
            .repository
            .scoped_usage_record_detail(request_id, scope)
            .await
            .map_err(observability_error)?;
        Ok(detail)
    }

    async fn usage_summary(
        &self,
        range: admin_observability::TimeRange,
        filter: admin_observability::UsageFilter,
    ) -> AdminStoreResult<admin_observability::UsageSummaryObservation> {
        let summary = self
            .repository
            .usage_summary(
                store_range(range).map_err(observability_error)?,
                store_usage_filter(filter),
            )
            .await
            .map_err(observability_error)?;
        Ok(admin_observability::UsageSummaryObservation {
            analytics: summary.analytics,
            range: admin_range(summary.range),
            requests: summary.requests,
            attempts: admin_attempt_metrics(summary.attempts),
        })
    }

    async fn usage_diagnostics(
        &self,
        range: admin_observability::TimeRange,
        filter: admin_observability::UsageFilter,
        dimension: admin_observability::DiagnosticDimension,
        limit: u16,
    ) -> AdminStoreResult<admin_observability::DiagnosticsObservation> {
        let observation = self
            .repository
            .usage_diagnostics(
                store_range(range).map_err(observability_error)?,
                store_usage_filter(filter),
                dimension,
                limit,
            )
            .await
            .map_err(observability_error)?;
        Ok(admin_diagnostics_observation(observation))
    }

    async fn list_ops_errors(
        &self,
        query: admin_observability::OpsErrorQuery,
    ) -> AdminStoreResult<admin_observability::OpsErrorPage> {
        let page = self
            .repository
            .list_ops_errors(store_ops_error_query(query)?)
            .await
            .map_err(observability_error)?;
        Ok(page)
    }
}

pub(crate) fn observability_error(
    error: StoreError,
) -> gateway_admin::ports::store::AdminStoreError {
    admin_store_error("observability", error)
}
