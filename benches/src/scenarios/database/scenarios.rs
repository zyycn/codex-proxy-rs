//! 通过 Store 测量原生查询、增量投影、写入与清理，并校验各场景结果

use std::{num::NonZeroU32, time::Duration};

use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use gateway_admin::{
    model::{
        PageSize,
        account_groups::AccountGroupListQuery,
        observability::{DashboardQuery, TimeRange},
        retention::RetentionTarget,
    },
    ports::{retention::RetentionStore, store::AccountGroupStore},
};
use gateway_core::{
    engine::{
        ModelRequestId, ProviderExecutionIdentity,
        budget::{ClientBudgetCharge, ClientBudgetPort},
    },
    policy::ClientApiKeyId,
    routing::{ProviderKind, ProviderOrigin},
};
use gateway_store::{
    StorePoolConfig,
    postgres::{
        ModelRequestAttemptStart, ModelRequestRepository, NewModelRequest, ObservabilityPageSize,
        ObservabilityQueryBudget, ObservabilityRange, PgAccountGroupRepository,
        PgClientBudgetStore, PgExecutionStore, PgObservabilityRepository,
        PgProviderAccountRepository, PgRequestAnalyticsRepository, PgRetentionRepository,
        ProviderAccountRepository, UsageRecordFilter, UsageRecordQuery,
    },
};

use crate::{
    Result,
    dataset::{self, Dataset},
    metrics::Recorder,
};

const BATCH: u32 = 100;

fn verify(actual: u64, expected: u64) -> Result<()> {
    if actual != expected {
        return Err(format!("预期 {expected}，实际 {actual}").into());
    }
    Ok(())
}

pub(super) async fn run(
    pool: &PgPool,
    config: StorePoolConfig,
    name: &str,
    rows: u32,
    iterations: u32,
) -> Result<Vec<Value>> {
    let budget = ObservabilityQueryBudget::try_new(
        config.max_connections / 2,
        Duration::from_secs(config.acquire_timeout_seconds),
        Duration::from_secs(config.observability_timeout_seconds),
    )?;
    let worker = PgRequestAnalyticsRepository::new(pool.clone(), budget.clone());
    let data = Dataset::prepare(pool, &worker, name, rows).await?;
    let mut metrics = Recorder::new(pool, name, iterations).await?;
    reads(pool, &budget, &data, &mut metrics).await?;

    // 额外写入置于所有读操作之后，保证原生查询面对同一份数据
    let extra = (iterations + 1) * BATCH;
    let projected = data.queue_projections(pool, extra).await?;
    metrics
        .measure(
            "projection_100",
            |_| worker.maintain(BATCH),
            |result| verify(result.projected_requests, BATCH.into()),
        )
        .await?;
    let (facts, plugin): (i64, i64) = sqlx::query_as(
        "select count(*), count(*) filter (where provider_origin = 'plugin')
         from request_analytics_facts",
    )
    .fetch_one(pool)
    .await?;
    verify(facts.try_into()?, projected)?;
    verify(
        plugin.try_into()?,
        if data.mixed { projected / 2 } else { 0 },
    )?;
    writes(pool, &budget, iterations, &mut metrics).await?;
    if data.mixed {
        dataset::seed_bindings(pool, extra).await?;
        let retention = PgRetentionRepository::new(pool.clone(), budget);
        let policy = retention.load_policy().await?;
        let limit = NonZeroU32::new(BATCH).ok_or("清理批次不能为空")?;
        metrics
            .measure(
                "expired_bindings_100",
                |_| {
                    retention.purge_batch(
                        RetentionTarget::PluginEndpointAccounts,
                        Utc::now(),
                        policy,
                        limit,
                    )
                },
                |removed| verify(removed, BATCH.into()),
            )
            .await?;
        let live: i64 = sqlx::query_scalar(
            "select count(*) from plugin_endpoint_accounts where expires_at > now()",
        )
        .fetch_one(pool)
        .await?;
        verify(live.try_into()?, 1)?;
    }
    Ok(metrics.results)
}

async fn reads(
    pool: &PgPool,
    budget: &ObservabilityQueryBudget,
    data: &Dataset,
    metrics: &mut Recorder<'_>,
) -> Result<()> {
    let range = data.range;
    let end = range.end;
    let visible = data.visible();
    let repo = PgObservabilityRepository::new(pool.clone(), None, budget.clone());
    let page_size = ObservabilityPageSize::new(20)?;
    for (name, page, model, count) in [
        ("requests_first", 1, None, visible),
        ("requests_deep", visible / 40 + 1, None, visible),
        ("requests_model", 1, Some("model-0"), data.matching(17)),
    ] {
        let query = UsageRecordQuery {
            range,
            current_page: page,
            page_size,
            status: Default::default(),
            filter: UsageRecordFilter {
                model: model.map(str::to_owned),
                ..Default::default()
            },
        };
        metrics
            .measure(
                name,
                |_| repo.list_usage_records(query.clone()),
                |result| {
                    verify(result.total, count.into())?;
                    verify(result.current_page.into(), page.into())?;
                    verify(result.items.len() as u64, count.min(20).into())?;
                    if result.items.iter().any(|item| {
                        item.provider_kind.as_deref() != Some("openai")
                            || (model.is_some() && item.requested_model_id.as_deref() != model)
                    }) {
                        return Err("请求记录超出平台或模型范围".into());
                    }
                    Ok(())
                },
            )
            .await?;
    }
    let dashboard = DashboardQuery::new(TimeRange::new(range.start, end)?, Default::default())?;
    metrics
        .measure(
            "dashboard",
            |_| repo.dashboard_summary(dashboard.clone(), end),
            |result| verify(result.requests.request_count, visible.into()),
        )
        .await?;
    let filter = UsageRecordFilter {
        client_api_key_ref: Some("bench-key-0".into()),
        ..Default::default()
    };
    metrics
        .measure(
            "key_usage",
            |_| repo.usage_summary(range, filter.clone()),
            |result| verify(result.requests.request_count, data.matching(4).into()),
        )
        .await?;
    let partial = ObservabilityRange::new(
        range.start + TimeDelta::minutes(7),
        end - TimeDelta::minutes(7),
    )?;
    metrics
        .measure(
            "partial_buckets",
            |_| repo.usage_summary(partial, UsageRecordFilter::default()),
            |result| {
                verify(
                    result.requests.request_count,
                    data.before_minute(1433) - data.before_minute(7),
                )
            },
        )
        .await?;
    let accounts = PgProviderAccountRepository::new(pool.clone());
    metrics
        .measure(
            "accounts",
            |_| accounts.list_provider_accounts(None, true),
            |items| verify(items.len() as u64, 10),
        )
        .await?;
    let groups = PgAccountGroupRepository::new(pool.clone(), budget.clone());
    let query = AccountGroupListQuery {
        page: 1,
        page_size: PageSize::new(20)?,
        search: None,
        enabled: None,
    };
    metrics
        .measure(
            "account_groups",
            |_| groups.list_account_groups(query.clone()),
            |result| {
                verify(
                    result.items.iter().map(|record| record.member_count).sum(),
                    10,
                )
            },
        )
        .await?;
    Ok(())
}

async fn writes(
    pool: &PgPool,
    budget: &ObservabilityQueryBudget,
    iterations: u32,
    metrics: &mut Recorder<'_>,
) -> Result<()> {
    let execution = PgExecutionStore::new(pool.clone(), budget.clone());
    metrics
        .measure("observation_write", |i| write(&execution, i), Ok)
        .await?;
    let ledger = PgClientBudgetStore::new(pool.clone());
    metrics
        .measure("key_settle", |i| settle(&ledger, i), Ok)
        .await?;
    settle(&ledger, 1).await?;
    let (charges, matches): (i64, i64) = sqlx::query_as(
        "select count(*), count(*) filter (where e.amount_usd = 0.01 and e.client_api_key_id = r.client_api_key_ref)
         from client_api_key_charge_events e left join model_requests r on r.id = e.request_id",
    )
    .fetch_one(pool)
    .await?;
    verify(charges.try_into()?, u64::from(iterations) + 1)?;
    verify(matches.try_into()?, u64::from(iterations) + 1)?;
    Ok(())
}

async fn settle(store: &PgClientBudgetStore, i: u32) -> Result<()> {
    store
        .settle(ClientBudgetCharge {
            request_id: ModelRequestId::new(format!("req_write_{i}"))?,
            key_id: ClientApiKeyId::new("bench-key-0")?,
            amount_usd: "0.01".parse()?,
            completed_at: std::time::SystemTime::now(),
        })
        .await?;
    Ok(())
}

async fn write(store: &PgExecutionStore, i: u32) -> Result<()> {
    let started_at = Utc::now();
    let request = NewModelRequest {
        id: format!("req_write_{i}"),
        client_api_key_ref: "bench-key-0".into(),
        client_api_key_name_snapshot: None,
        config_revision: 1,
        routing_scope: "all".into(),
        routing_group_refs: vec![],
        routing_group_names_snapshot: json!([]),
        protocol: "openai".into(),
        operation: "responses".into(),
        endpoint: "/v1/responses".into(),
        client_transport: "http_sse".into(),
        requested_model_id: Some("model-0".into()),
        client_ip: None,
        user_agent: None,
        reasoning_effort: None,
        reasoning_preset: None,
        request_kind: None,
        subagent_kind: None,
        compact: false,
        continuation: Default::default(),
        image_generation_requested: false,
        admission_decision_ms: None,
        started_at,
        lease_expires_at: started_at + TimeDelta::minutes(5),
    };
    let attempt = ModelRequestAttemptStart {
        reasoning_effort: None,
        model_request_id: request.id.clone(),
        attempt_count: 1,
        provider: ProviderExecutionIdentity {
            kind: ProviderKind::new("openai")?,
            origin: ProviderOrigin::Builtin,
            operation: None,
        },
        account_snapshot: None,
        provider_account_ref: Some("acct_0".into()),
        upstream_model_id: Some("model-0".into()),
        upstream_transport: "http_sse".into(),
        http_version: None,
        account_selection_wait_ms: None,
        capacity_used_slots: None,
        capacity_total_slots: None,
    };
    store
        .insert_model_request_with_first_attempt(request, attempt)
        .await?;
    Ok(())
}
