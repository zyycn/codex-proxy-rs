//! 持久化统计队列、重复投影、删除修正与筛选口径的数据库验收

use chrono::{DateTime, TimeDelta, Utc};
use gateway_store::{
    RequestAnalyticsCycle,
    postgres::{
        DiagnosticDimension, ObservabilityRange, PgRequestAnalyticsRepository, UsageRecordFilter,
    },
};

use super::{TestDatabase, drain_analytics, observability_query_budget, observability_repository};

pub(super) async fn seed(pool: &sqlx::PgPool, id: &str, start: DateTime<Utc>, groups: &[&str]) {
    let names = groups
        .iter()
        .map(|id| format!("历史 {id}"))
        .collect::<Vec<_>>();
    let observation = serde_json::json!({
        "request": {"configRevision":1,"protocol":"openai","endpoint":"/v1/responses","compact":false,"clientApiKeyNameSnapshot":"历史 Key"},
        "routing": {"scope":if groups.is_empty(){"all"}else{"groups"},"groupRefs":groups,"groupNamesSnapshot":names},
        "timings":{"local":{"latencyMs":100,"firstTokenMs":50}}
    });
    sqlx::query("insert into model_requests(id,client_api_key_ref,operation,client_transport,provider_kind,requested_model_id,outcome,client_status_code,downstream_committed_at,input_tokens,output_tokens,total_tokens,started_at,recovery_lease_expires_at,completed_at,request_observation_json) values($1,'key_analytics','responses','http_sse','openai','model_a','succeeded',200,$2+interval '1 minute',100,20,120,$2,$2+interval '2 minutes',$2+interval '1 minute',$3)")
        .bind(id).bind(start).bind(observation).execute(pool).await.expect("seed analytic request");
}

#[tokio::test]
async fn token_counts_are_non_billable_across_usage_and_key_read_paths() {
    use gateway_admin::{
        model::observability::{KeyUsageMetric, TimeRange, UsageRecordStatus},
        ports::store::ObservabilityStore as _,
    };
    use gateway_core::policy::ClientApiKeyId;
    use gateway_store::postgres::{
        ObservabilityPageSize, PgAdminObservabilityStore, UsageRecordQuery,
    };

    let Some(db) = TestDatabase::create("analytics_count_cost").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, provider) in [("local", "openai"), ("native", "antigravity")] {
        seed(&db.pool, id, start + TimeDelta::minutes(5), &[]).await;
        sqlx::query(
            "update model_requests set operation='count_tokens',provider_kind=$2,
            input_tokens=null,output_tokens=null,total_tokens=null where id=$1",
        )
        .bind(id)
        .bind(provider)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    drain_analytics(&db.pool).await;
    let repo = observability_repository(&db.pool);
    let admin = PgAdminObservabilityStore::new(db.pool.clone(), None, observability_query_budget());
    let key = ClientApiKeyId::new("key_analytics").unwrap();
    for minutes in [10, 15, 60] {
        let end = start + TimeDelta::minutes(minutes);
        let range = ObservabilityRange::new(start, end).unwrap();
        let summary = repo.usage_summary(range, Default::default()).await.unwrap();
        assert_eq!(summary.requests.request_count, 2);
        assert_eq!(summary.requests.total_tokens, 0);
        assert!(summary.attempts.costs.is_empty());
        assert_eq!(summary.attempts.cost_coverage.unavailable_count, 0);
        assert_eq!(summary.attempts.cost_coverage.not_billable_count, 2);
        let period = TimeRange::new(start, end).unwrap();
        let stats = admin
            .client_key_statistics(period, &key, KeyUsageMetric::CostUsd)
            .await
            .unwrap();
        assert_eq!(stats.totals.cost_usd.as_deref(), Some("0"));
        assert!(!stats.totals.has_missing_cost);
        assert!(!stats.totals.has_estimated_cost);
        let models = admin.client_key_models(period, &key).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].totals.cost_usd, stats.totals.cost_usd);
        assert!(!models[0].totals.has_missing_cost);
    }
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let page = repo
        .list_usage_records(UsageRecordQuery {
            status: UsageRecordStatus::Success,
            range,
            filter: Default::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    for item in page.items {
        assert_eq!(item.cost_source, "not_billable");
        assert!(item.billing.is_none());
        let detail = repo.usage_record_detail(&item.id).await.unwrap();
        assert_eq!(detail.request.cost_source, item.cost_source);
    }
    // 跨日汇总时，免费计数的展示金额不能让另一天的缺价生成看似有已知金额。
    seed(&db.pool, "next_day", start + TimeDelta::days(1), &[]).await;
    drain_analytics(&db.pool).await;
    let two_days = TimeRange::new(start, start + TimeDelta::days(2)).unwrap();
    let stats = admin
        .client_key_statistics(two_days, &key, KeyUsageMetric::CostUsd)
        .await
        .unwrap();
    assert!(stats.totals.has_missing_cost);
    assert_eq!(stats.totals.cost_usd, None);
    let models = admin.client_key_models(two_days, &key).await.unwrap();
    assert!(models[0].totals.has_missing_cost);
    assert_eq!(models[0].totals.cost_usd, None);

    // 同一桶内补入缺价生成和带真实金额的计数，不能掩盖缺价，也不能丢掉显式金额。
    seed(&db.pool, "unpriced", start + TimeDelta::minutes(5), &[]).await;
    sqlx::query(
        "update model_requests set cost_source='provider_reported', cost_amount=1.25,
        cost_currency='USD' where id='native'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    drain_analytics(&db.pool).await;
    let summary = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(summary.attempts.cost_coverage.unavailable_count, 1);
    assert_eq!(summary.attempts.cost_coverage.not_billable_count, 1);
    assert_eq!(summary.attempts.cost_coverage.provider_reported_count, 1);
    assert_eq!(summary.attempts.costs[0].amount.as_str(), "1.25");
    let period = TimeRange::new(range.start, range.end).unwrap();
    let stats = admin
        .client_key_statistics(period, &key, KeyUsageMetric::CostUsd)
        .await
        .unwrap();
    assert!(stats.totals.has_missing_cost);
    db.close().await;
}

#[tokio::test]
async fn usage_summary_preserves_counts_latency_samples_and_costs_across_read_paths() {
    let Some(database) = TestDatabase::create("analytics_summary_projection").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, minute, latency, currency, amount, key, provider, outcome) in [
        (
            "summary_zero",
            5,
            Some(0_i64),
            Some("USD"),
            Some("0"),
            "key_analytics",
            "openai",
            "succeeded",
        ),
        (
            "summary_usd",
            20,
            Some(101),
            Some("USD"),
            Some("1.25"),
            "key_analytics",
            "openai",
            "succeeded",
        ),
        (
            "summary_cny",
            35,
            None,
            Some("CNY"),
            Some("2.50"),
            "key_analytics",
            "openai",
            "succeeded",
        ),
        (
            "summary_unknown",
            50,
            Some(303),
            None,
            None,
            "key_analytics",
            "openai",
            "succeeded",
        ),
        (
            "summary_cancelled",
            65,
            Some(999),
            Some("USD"),
            Some("777"),
            "key_analytics",
            "openai",
            "cancelled",
        ),
        (
            "summary_outside",
            130,
            Some(999),
            Some("USD"),
            Some("999"),
            "key_analytics",
            "openai",
            "succeeded",
        ),
        (
            "summary_other_key",
            5,
            Some(999),
            Some("USD"),
            Some("99"),
            "key_other",
            "openai",
            "succeeded",
        ),
        (
            "summary_other_provider",
            5,
            Some(999),
            Some("USD"),
            Some("99"),
            "key_analytics",
            "xai",
            "succeeded",
        ),
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(minute), &[]).await;
        sqlx::query("update model_requests set provider_kind=$2,provider_account_ref='account_summary',client_api_key_ref=$3,upstream_transport='http_sse',attempt_count=1,upstream_send_state='sent',outcome=$4,client_status_code=case when $4='cancelled' then 499 else 200 end,cost_source=case when $5::text is null then 'unavailable' else 'provider_reported' end,cost_currency=$5,cost_amount=$6::text::numeric,request_observation_json=jsonb_set(request_observation_json,'{timings,local}',jsonb_strip_nulls(jsonb_build_object('latencyMs',$7::bigint))) where id=$1")
            .bind(id).bind(provider).bind(key).bind(outcome).bind(currency).bind(amount).bind(latency)
            .execute(&database.pool).await.unwrap();
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let full = ObservabilityRange::new(start, start + TimeDelta::hours(2)).unwrap();
    let edges = ObservabilityRange::new(
        start + TimeDelta::minutes(4),
        start + TimeDelta::minutes(66),
    )
    .unwrap();
    let filter = UsageRecordFilter {
        provider_kind: Some("openai".into()),
        client_api_key_ref: Some("key_analytics".into()),
        ..Default::default()
    };
    let exact_filter = UsageRecordFilter {
        transport: Some("http_sse".into()),
        ..filter.clone()
    };
    for (range, filter, approximate) in [
        (full, filter.clone(), true),
        (edges, filter.clone(), true),
        (full, exact_filter.clone(), false),
    ] {
        let summary = repo.usage_summary(range, filter.clone()).await.unwrap();
        let diagnostics = repo
            .usage_diagnostics(range, filter.clone(), DiagnosticDimension::Provider, 100)
            .await
            .unwrap();
        let overview = repo
            .usage_insights_observation(
                range,
                filter,
                gateway_admin::model::observability::Granularity::Hour,
                true,
            )
            .await
            .unwrap()
            .overview;
        assert_eq!(summary.requests, (&overview.requests).into());
        assert_eq!(
            (
                summary.requests.request_count,
                summary.requests.success_count,
                summary.requests.cancelled_count
            ),
            (5, 4, 1)
        );
        assert_eq!(
            (
                summary.requests.latency_sum_ms,
                summary.requests.latency_count
            ),
            (404, 3)
        );
        // 404 / 3 的余数不能使同一批请求在热点诊断里多出一毫秒
        assert_eq!(diagnostics.items.len(), 1);
        assert_eq!(diagnostics.items[0].average_latency_ms, Some(134));
        assert_eq!(summary.requests.total_tokens, 480);
        assert_eq!(summary.attempts.attempt_count, 5);
        assert_eq!(summary.attempts.cost_coverage.provider_reported_count, 3);
        assert_eq!(summary.attempts.cost_coverage.unavailable_count, 1);
        assert_eq!(summary.attempts.costs, overview.attempts.costs);
        assert_eq!(
            summary
                .attempts
                .costs
                .iter()
                .map(|cost| (cost.currency.as_str(), cost.amount.as_str()))
                .collect::<Vec<_>>(),
            vec![("CNY", "2.5"), ("USD", "1.25")]
        );
        assert_eq!(summary.analytics.percentiles_approximate, approximate);
    }
    let empty = repo
        .usage_summary(
            full,
            UsageRecordFilter {
                client_api_key_ref: Some("key_missing".into()),
                ..filter.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(empty.requests, Default::default());
    assert!(empty.attempts.costs.is_empty());
    let other = repo
        .usage_summary(
            full,
            UsageRecordFilter {
                client_api_key_ref: Some("key_other".into()),
                ..filter
            },
        )
        .await
        .unwrap();
    assert_eq!(other.requests.request_count, 1);
    assert_eq!(other.attempts.costs[0].amount.as_str(), "99");

    // 事实摘要按币种合并时，零毫秒是一个样本，缺少延迟和空结果均不能补造样本
    for (minute, request_count, latency_count) in [(5, 1, 1), (35, 1, 0), (90, 0, 0)] {
        let range = ObservabilityRange::new(
            start + TimeDelta::minutes(minute),
            start + TimeDelta::minutes(minute + 1),
        )
        .unwrap();
        let summary = repo
            .usage_summary(range, exact_filter.clone())
            .await
            .unwrap();
        assert_eq!(summary.requests.request_count, request_count);
        assert_eq!(summary.requests.latency_count, latency_count);
        assert_eq!(summary.requests.latency_sum_ms, 0);
        let diagnostics = repo
            .usage_diagnostics(
                range,
                exact_filter.clone(),
                DiagnosticDimension::Provider,
                100,
            )
            .await
            .unwrap();
        assert_eq!(diagnostics.items.len() as u64, request_count);
        if let Some(item) = diagnostics.items.first() {
            assert_eq!(item.average_latency_ms, (latency_count == 1).then_some(0));
        }
    }

    // 单独验证事实费用聚合：空实际金额不造零币种，空币种仍保留情景费用
    sqlx::query("update request_analytics_facts set cost_amount=case when id='summary_zero' then null else cost_amount end,standard_cost_amount=case id when 'summary_zero' then 0.1 when 'summary_usd' then 0.2 when 'summary_cny' then 0.3 when 'summary_unknown' then 0.4 when 'summary_cancelled' then 999 end,no_cache_cost_amount=case id when 'summary_zero' then 0.2 when 'summary_usd' then 0.4 when 'summary_cny' then 0.6 when 'summary_unknown' then 0.8 when 'summary_cancelled' then 999 end")
        .execute(&database.pool).await.unwrap();
    let summary = repo
        .usage_summary(full, exact_filter.clone())
        .await
        .unwrap();
    let insights = repo
        .usage_insights_observation(
            full,
            exact_filter,
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        insights.costs[0].standard_amount.as_ref().unwrap().as_str(),
        "1"
    );
    assert_eq!(
        insights.costs[0].no_cache_amount.as_ref().unwrap().as_str(),
        "2"
    );
    assert_eq!(
        insights
            .overview
            .attempts
            .costs
            .iter()
            .map(|cost| (cost.currency.as_str(), cost.amount.as_str()))
            .collect::<Vec<_>>(),
        vec![("CNY", "2.5"), ("USD", "1.25")]
    );
    assert!(insights.costs[1].standard_amount.is_none());
    assert_eq!(summary.requests, (&insights.overview.requests).into());
    assert_eq!(summary.attempts.costs, insights.overview.attempts.costs);
    database.close().await;
}

#[tokio::test]
async fn provider_counts_match_for_rollups_boundaries_and_filtered_facts() {
    let Some(database) = TestDatabase::create("analytics_provider_counts").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for id in [
        "provider_counts_ok",
        "provider_counts_fail",
        "provider_counts_unrouted",
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(5), &[]).await;
    }
    sqlx::query("update model_requests set provider_kind=null where id='provider_counts_unrouted'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("update model_requests set provider_account_ref='account_provider_counts',upstream_transport='http',attempt_count=case when id='provider_counts_ok' then 2 else 1 end where id in ('provider_counts_ok','provider_counts_fail')")
        .execute(&database.pool).await.unwrap();
    sqlx::query("update model_requests set outcome='failed',client_status_code=502,downstream_committed_at=null where id='provider_counts_fail'")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let full = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let edge =
        ObservabilityRange::new(start + TimeDelta::minutes(4), start + TimeDelta::minutes(6))
            .unwrap();
    // 同一批请求分别走完整桶、首尾事实与筛选回退，供应商计数不能随读取路径变化
    for (range, filter) in [
        (full, UsageRecordFilter::default()),
        (edge, UsageRecordFilter::default()),
        (
            full,
            UsageRecordFilter {
                search: Some("model_".to_owned()),
                ..Default::default()
            },
        ),
    ] {
        let summary = repo
            .usage_insights_observation(
                range,
                filter.clone(),
                gateway_admin::model::observability::Granularity::Hour,
                true,
            )
            .await
            .map(|snapshot| snapshot.overview)
            .unwrap();
        assert_eq!(summary.requests.request_count, 2);
        let providers = summary
            .providers
            .into_iter()
            .map(|provider| {
                (
                    provider.provider_kind,
                    (
                        provider.request_count,
                        provider.attempt_count,
                        provider.failure_count,
                        provider.total_tokens,
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            providers,
            std::collections::BTreeMap::from([("openai".to_owned(), (2, 3, 1, 120))])
        );
        let diagnostic = repo
            .usage_diagnostics(range, filter, DiagnosticDimension::Provider, 100)
            .await
            .unwrap();
        assert_eq!(diagnostic.total_request_count, 2);
        let openai = diagnostic
            .items
            .iter()
            .find(|item| item.key == "openai")
            .unwrap();
        assert_eq!(
            (
                openai.request_count,
                openai.success_count,
                openai.failure_count,
                openai.attempt_count,
                openai.total_tokens
            ),
            (2, 1, 1, 3, 120)
        );
        assert_eq!(openai.average_latency_ms, Some(100));
        // 汇总桶沿用直方图近似值，诊断与完整指标读取必须给出相同分位数
        assert_eq!(
            openai.latency_p95_ms,
            summary
                .requests
                .latency_percentiles
                .p95_ms
                .map(|value| value.as_f64().round() as u64)
        );
        assert_eq!(
            openai.first_token_p95_ms,
            summary
                .requests
                .first_token_latency_percentiles
                .p95_ms
                .map(|value| value.as_f64().round() as u64)
        );
        assert_eq!(openai.retry_count, 1);
        assert_eq!(openai.retried_request_count, 1);
        assert_eq!(openai.cancelled_count + openai.incomplete_count, 0);
        assert_eq!(openai.cost_coverage.unavailable_count, 1);
    }
    database.close().await;
}

#[tokio::test]
async fn health_counters_match_for_rollups_and_facts_without_counting_recovery_or_cancelled_499() {
    let Some(database) = TestDatabase::create("analytics_health_counters").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, outcome, status) in [
        ("health_success", "succeeded", 200),
        ("health_failed", "failed", 502),
        ("health_incomplete", "incomplete", 200),
        ("health_caller", "failed", 400),
        ("health_cancelled", "cancelled", 499),
        ("health_recovered", "failed", 502),
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(5), &[]).await;
        sqlx::query("update model_requests set outcome=$2,client_status_code=$3,provider_kind=case when $1='health_success' then 'xai' else 'openai' end where id=$1")
            .bind(id)
            .bind(outcome)
            .bind(status)
            .execute(&database.pool)
            .await
            .unwrap();
    }
    sqlx::query("update model_requests set recovered_at=completed_at,recovery_request_id='health_success',recovery_attempt_count=1,request_observation_json=request_observation_json||jsonb_build_object('recovery',jsonb_build_object('retryDelayMs',0,'totalLatencyMs',1)) where id='health_recovered'")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    // 即使已存储的桶把 499 计入调用方错误，查询也应将其归为取消
    sqlx::raw_sql("update request_analytics_15m set counts=jsonb_set(counts,'{caller_error_count}','1') where outcome='cancelled'; update request_analytics_1h set counts=jsonb_set(counts,'{caller_error_count}','1') where outcome='cancelled'")
        .execute(&database.pool).await.unwrap();
    let repo = observability_repository(&database.pool);
    let full = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    // 完整小时桶、十五分钟桶、边界事实与筛选回退复用同一批请求
    for (range, filter) in [
        (full, UsageRecordFilter::default()),
        (
            ObservabilityRange::new(start, start + TimeDelta::minutes(15)).unwrap(),
            UsageRecordFilter::default(),
        ),
        (
            ObservabilityRange::new(start + TimeDelta::minutes(4), start + TimeDelta::minutes(6))
                .unwrap(),
            UsageRecordFilter::default(),
        ),
        (
            full,
            UsageRecordFilter {
                search: Some("model_".to_owned()),
                ..Default::default()
            },
        ),
    ] {
        let snapshot = repo
            .usage_insights_observation(
                range,
                filter.clone(),
                gateway_admin::model::observability::Granularity::Hour,
                true,
            )
            .await
            .unwrap();
        let counts = snapshot.overview.requests;
        assert_eq!(
            (
                counts.request_count,
                counts.success_count,
                counts.failure_count,
                counts.incomplete_count,
                counts.cancelled_count,
                counts.caller_error_count
            ),
            (5, 1, 2, 1, 1, 1)
        );
        let diagnostic = repo
            .usage_diagnostics(range, filter, DiagnosticDimension::Model, 100)
            .await
            .unwrap();
        assert_eq!(diagnostic.total_request_count, 5);
        assert_eq!(diagnostic.items.len(), 1);
        let counts = &diagnostic.items[0];
        assert_eq!(counts.providers, ["openai", "xai"]);
        assert_eq!(
            (
                counts.request_count,
                counts.success_count,
                counts.failure_count,
                counts.incomplete_count,
                counts.cancelled_count,
                counts.caller_error_count
            ),
            (5, 1, 2, 1, 1, 1)
        );
    }
    database.close().await;
}

#[tokio::test]
async fn insights_share_bucket_states_without_merging_exact_percentiles() {
    let Some(database) = TestDatabase::create("analytics_shared_insights").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (index, latency) in [10_i64, 1000, 2000, 3000].into_iter().enumerate() {
        let id = format!("insights_{index}");
        let minute = if index == 0 { 1 } else { 16 };
        seed(
            &database.pool,
            &id,
            start + TimeDelta::minutes(minute),
            &["insights_group"],
        )
        .await;
        sqlx::query("update model_requests set request_observation_json=jsonb_set(request_observation_json,'{timings,local}',jsonb_build_object('latencyMs',$2::bigint,'firstTokenMs',5)) where id=$1")
            .bind(id).bind(latency).execute(&database.pool).await.unwrap();
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    for filter in [
        UsageRecordFilter::default(),
        UsageRecordFilter {
            search: Some("model_".to_owned()),
            ..Default::default()
        },
    ] {
        let expected = repo
            .usage_insights_observation(
                range,
                filter.clone(),
                gateway_admin::model::observability::Granularity::Hour,
                true,
            )
            .await
            .map(|snapshot| snapshot.overview)
            .unwrap();
        if filter.search.is_some() {
            assert_eq!(
                expected
                    .requests
                    .latency_percentiles
                    .p50_ms
                    .unwrap()
                    .as_f64(),
                1500.0
            );
        }
        for granularity in [
            gateway_admin::model::observability::Granularity::FifteenMinutes,
            gateway_admin::model::observability::Granularity::Hour,
        ] {
            let observation = repo
                .usage_insights_observation(range, filter.clone(), granularity, true)
                .await
                .unwrap();
            assert_eq!(observation.overview.requests, expected.requests);
            assert_eq!(observation.overview.providers, expected.providers);
            assert_eq!(
                observation.overview.analytics.percentiles_approximate,
                expected.analytics.percentiles_approximate
            );
            assert_eq!(
                observation
                    .trend
                    .iter()
                    .map(|point| point.metrics.request_count)
                    .sum::<u64>(),
                4
            );
            assert!(observation.costs.iter().all(|point| point.standard_amount.is_none() && point.no_cache_amount.is_none()));
        }
    }
    database.close().await;
}

#[tokio::test]
async fn contains_search_ignores_request_ids_and_matches_snapshot_names() {
    let Some(database) = TestDatabase::create("analytics_search_contains").await else {
        return;
    };
    let start = Utc::now() - TimeDelta::hours(1);
    for id in ["literal_1", "literalX1", "snapshot_only"] {
        seed(&database.pool, id, start, &[]).await;
    }
    sqlx::query("update model_requests set request_observation_json=jsonb_set(request_observation_json,'{request,clientApiKeyNameSnapshot}','\"literal_name\"'::jsonb) where id='snapshot_only'")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let result = observability_repository(&database.pool)
        .usage_summary(
            ObservabilityRange::new(start - TimeDelta::seconds(1), start + TimeDelta::seconds(1))
                .unwrap(),
            UsageRecordFilter {
                search: Some("eral_".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.requests.request_count, 1);
    assert_eq!(result.requests.total_tokens, 120);
    database.close().await;
}

#[tokio::test]
async fn opaque_identifiers_preserve_long_values_and_response_or_counts_each_request_once() {
    let Some(database) = TestDatabase::create("analytics_opaque_identifiers").await else {
        return;
    };
    let start = Utc::now() - TimeDelta::hours(1);
    seed(&database.pool, "long_response", start, &[]).await;
    seed(&database.pool, "short_response", start, &[]).await;
    // 不可高度压缩的长值同时验证真实源表和投影，不能为索引方便截断 opaque ID
    let opaque: String =
        sqlx::query_scalar("select string_agg(md5(n::text),'') from generate_series(1,256)n")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(opaque.len(), 8192);
    sqlx::query("update model_requests set client_response_id=$1,upstream_response_id=$1,upstream_request_id=$2 where id='long_response'")
        .bind(opaque.as_bytes()).bind(&opaque).execute(&database.pool).await.unwrap();
    sqlx::query("update model_requests set client_response_id=convert_to('short_response','UTF8'),upstream_request_id='short_upstream' where id='short_response'")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let projected: (Vec<u8>, Vec<u8>, String) = sqlx::query_as("select client_response_id,upstream_response_id,upstream_request_id from request_analytics_facts where id='long_response'")
        .fetch_one(&database.pool).await.unwrap();
    assert_eq!(projected.0, opaque.as_bytes());
    assert_eq!(projected.1, opaque.as_bytes());
    assert_eq!(projected.2, opaque);
    let range =
        ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::minutes(1))
            .unwrap();
    let repo = observability_repository(&database.pool);
    for filter in [
        UsageRecordFilter {
            response_id: Some(opaque),
            ..Default::default()
        },
        UsageRecordFilter {
            upstream_request_id: Some("short_upstream".to_owned()),
            ..Default::default()
        },
    ] {
        let result = repo.usage_summary(range, filter).await.unwrap();
        assert_eq!(result.requests.request_count, 1);
        assert_eq!(result.requests.total_tokens, 120);
    }
    database.close().await;
}

#[tokio::test]
async fn mixed_billing_projection_keeps_costs_with_their_requests_after_replay() {
    let Some(database) = TestDatabase::create("analytics_mixed_costs").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, minute, source, amount) in [
        ("plan_a", 1, "calculated", "1.25"),
        ("plan_b", 2, "provider_reported", "100"),
        ("plan_c", 3, "calculated", "2.5"),
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(minute), &[]).await;
        sqlx::query("update model_requests set provider_kind='openai', provider_account_ref='account_summary',
            upstream_model_id='model_a', upstream_transport='http_sse', attempt_count=1, upstream_send_state='sent',
            cost_source=$2, cost_currency='USD', cost_amount=$3::text::numeric where id=$1")
            .bind(id).bind(source).bind(amount).execute(&database.pool).await.unwrap();
    }
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    for (replay, expected) in [(false, "3.75"), (true, "2.5")] {
        if replay {
            // 费用来源变化只撤销该请求的情景费用，重复投影不能累加另一条请求
            sqlx::query(
                "update model_requests set cost_source='provider_reported' where id='plan_a'",
            )
            .execute(&database.pool)
            .await
            .unwrap();
            sqlx::query("select enqueue_request_analytics('plan_c')")
                .execute(&database.pool)
                .await
                .unwrap();
        }
        drain_analytics(&database.pool).await;
        for filter in [
            UsageRecordFilter::default(),
            UsageRecordFilter {
                transport: Some("http_sse".into()),
                ..Default::default()
            },
        ] {
            let insights = repo
                .usage_insights_observation(
                    range,
                    filter,
                    gateway_admin::model::observability::Granularity::Hour,
                    true,
                )
                .await
                .unwrap();
            assert_eq!(insights.overview.requests.request_count, 3);
            assert_eq!(
                insights.overview.attempts.costs[0].amount.as_str(),
                "103.75"
            );
            let point = &insights.costs[0];
            assert_eq!(point.standard_amount.as_ref().unwrap().as_str(), expected);
            assert_eq!(point.no_cache_amount.as_ref().unwrap().as_str(), expected);
        }
    }
    database.close().await;
}

#[tokio::test]
async fn projection_replay_late_ops_and_deletion_preserve_exact_contributions() {
    let Some(database) = TestDatabase::create("analytics_lifecycle").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:01:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed(&database.pool, "req_analytics_a", start, &["group_a"]).await;
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::hours(2))
        .unwrap();
    assert!(
        repo.usage_summary(range, Default::default()).await.is_err(),
        "building must not masquerade as zero"
    );
    drain_analytics(&database.pool).await;
    let original = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(original.requests.request_count, 1);
    assert_eq!(original.requests.total_tokens, 120);
    assert_eq!(original.attempts.failure_count, 0);
    sqlx::query("insert into ops_events(id,model_request_id,attempt_index,level,component,operation,failure_kind,status_code,message,created_at) values('ops_analytics_late','req_analytics_a',1,'warning','routing','responses','rate_limited',429,'late observation',$1)")
        .bind(start+TimeDelta::seconds(10)).execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let with_ops = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(with_ops.attempts.failure_count, 1);
    assert_eq!(with_ops.attempts.rate_limited_count, 1);
    sqlx::query("select enqueue_request_analytics('req_analytics_a')")
        .execute(&database.pool)
        .await
        .unwrap();
    drain_analytics(&database.pool).await;
    assert_eq!(
        repo.usage_summary(range, Default::default())
            .await
            .unwrap()
            .attempts,
        with_ops.attempts
    );
    sqlx::query("delete from model_requests where id='req_analytics_a'")
        .execute(&database.pool)
        .await
        .unwrap();
    let pending = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(pending.requests.request_count, 1);
    assert_eq!(pending.attempts.failure_count, 1);
    assert_eq!(
        pending.analytics.state,
        gateway_admin::model::observability::AnalyticsState::Lagging
    );
    drain_analytics(&database.pool).await;
    let deleted = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(deleted.requests.request_count, 0);
    assert_eq!(deleted.attempts.failure_count, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from request_analytics_15m")
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        0
    );
    database.close().await;
}

#[tokio::test]
async fn rolled_back_source_changes_and_late_commits_do_not_lose_queue_work() {
    let Some(database) = TestDatabase::create("analytics_transactions").await else {
        return;
    };
    let start = Utc::now() - TimeDelta::hours(1);
    seed(&database.pool, "req_analytics_tx", start, &[]).await;
    drain_analytics(&database.pool).await;
    let mut transaction = database.pool.begin().await.unwrap();
    sqlx::query("update model_requests set total_tokens=900 where id='req_analytics_tx'")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.rollback().await.unwrap();
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    assert_eq!(worker.status().await.unwrap().pending_requests, 0);
    let mut transaction = database.pool.begin().await.unwrap();
    sqlx::query("update model_requests set total_tokens=240 where id='req_analytics_tx'")
        .execute(&mut *transaction)
        .await
        .unwrap();
    // 序列已分配但尚未提交，Worker 不得把最大版本误认为全部处理完成
    worker.maintain(100).await.unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(worker.status().await.unwrap().pending_requests, 1);
    drain_analytics(&database.pool).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select total_tokens from request_analytics_facts where id='req_analytics_tx'"
        )
        .fetch_one(&database.pool)
        .await
        .unwrap(),
        240
    );
    database.close().await;
}

#[tokio::test]
async fn dirty_buckets_replace_each_historical_request_contribution_once() {
    let Some(database) = TestDatabase::create("analytics_groups").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:01:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed(
        &database.pool,
        "req_group_a",
        start,
        &["group_a", "group_b"],
    )
    .await;
    seed(
        &database.pool,
        "req_group_b",
        start + TimeDelta::minutes(1),
        &["group_b"],
    )
    .await;
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::hours(2))
        .unwrap();
    let result = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(result.requests.request_count, 2);
    // 已投影但桶待重建时整个桶用事实替换，不能叠加旧桶贡献
    sqlx::query("update request_analytics_facts set total_tokens=333 where id='req_group_a'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values(date_bin(interval '15 minutes',$1::timestamptz,timestamptz '2000-01-01 UTC'),now())").bind(start).execute(&database.pool).await.unwrap();
    let result = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(result.requests.request_count, 2);
    assert_eq!(result.requests.total_tokens, 453);
    database.close().await;
}

#[tokio::test]
async fn historical_deletion_does_not_block_disjoint_recent_statistics() {
    let Some(database) = TestDatabase::create("analytics_delete_range").await else {
        return;
    };
    let now = Utc::now();
    seed(
        &database.pool,
        "req_deleted_history",
        now - TimeDelta::days(20),
        &[],
    )
    .await;
    seed(
        &database.pool,
        "req_recent_history",
        now - TimeDelta::hours(1),
        &[],
    )
    .await;
    drain_analytics(&database.pool).await;
    sqlx::query("delete from model_requests where id='req_deleted_history'")
        .execute(&database.pool)
        .await
        .unwrap();
    let repo = observability_repository(&database.pool);
    let recent = ObservabilityRange::new(now - TimeDelta::days(1), now).unwrap();
    assert_eq!(
        repo.usage_summary(recent, Default::default())
            .await
            .unwrap()
            .requests
            .request_count,
        1
    );
    let history = ObservabilityRange::new(now - TimeDelta::days(30), now).unwrap();
    assert_eq!(
        repo.usage_summary(history, Default::default())
            .await
            .unwrap()
            .requests
            .request_count,
        2
    );
    drain_analytics(&database.pool).await;
    assert_eq!(
        repo.usage_summary(history, Default::default())
            .await
            .unwrap()
            .requests
            .request_count,
        1
    );
    database.close().await;
}

#[tokio::test]
async fn obsolete_projection_versions_rebuild_from_source_without_double_counting() {
    let Some(database) = TestDatabase::create("analytics_version_rebuild").await else {
        return;
    };
    let now = Utc::now();
    seed(
        &database.pool,
        "req_version_rebuild",
        now - TimeDelta::hours(1),
        &[],
    )
    .await;
    seed(
        &database.pool,
        "req_version_second",
        now - TimeDelta::hours(2),
        &[],
    )
    .await;
    drain_analytics(&database.pool).await;
    sqlx::query("update request_analytics_build_state set schema_version=0,histogram_version=0")
        .execute(&database.pool)
        .await
        .unwrap();
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(now - TimeDelta::days(1), now).unwrap();
    assert!(repo.usage_summary(range, Default::default()).await.is_err());
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    worker.maintain(1).await.unwrap();
    assert!(worker.status().await.unwrap().building);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from request_analytics_facts")
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        1
    );
    assert!(repo.usage_summary(range, Default::default()).await.is_err());
    // 重建中新的源变更仍排队，销毁 Worker 后由新实例继续已经提交的清理阶段
    sqlx::query("update model_requests set total_tokens=240 where id='req_version_rebuild'")
        .execute(&database.pool)
        .await
        .unwrap();
    drop(worker);
    drain_analytics(&database.pool).await;
    let rebuilt = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(rebuilt.requests.request_count, 2);
    assert_eq!(rebuilt.requests.total_tokens, 360);
    assert_eq!(rebuilt.analytics.schema_version, 1);
    assert_eq!(rebuilt.analytics.histogram_version, 1);
    database.close().await;
}

#[tokio::test]
async fn interrupted_quarters_restart_changed_versions_and_publish_one_consistent_hour() {
    let Some(database) = TestDatabase::create("analytics_staged_versions").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:01:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, offset) in [
        ("stage_a", 0),
        ("stage_b", 1),
        ("stage_c", 15),
        ("stage_d", 16),
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(offset), &[]).await;
    }
    drain_analytics(&database.pool).await;
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) select distinct date_bin(interval '15 minutes',started_at,timestamptz '2000-01-01 UTC'),now() from request_analytics_facts")
        .execute(&database.pool).await.unwrap();
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    for _ in 0..32 {
        worker.maintain(1).await.unwrap();
        let started:bool=sqlx::query_scalar("select exists(select 1 from request_analytics_pending_buckets where build_phase=1 and build_id is not null)").fetch_one(&database.pool).await.unwrap();
        if started {
            break;
        }
    }
    let range = ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::hours(1))
        .unwrap();
    let repo = observability_repository(&database.pool);
    assert_eq!(
        repo.usage_summary(range, Default::default())
            .await
            .unwrap()
            .requests
            .request_count,
        4,
        "dirty partial rollups must be ignored"
    );
    sqlx::query("update model_requests set total_tokens=900 where id='stage_a'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("delete from model_requests where id='stage_c'")
        .execute(&database.pool)
        .await
        .unwrap();
    // 显式重建会更换版本，Worker 需要丢弃已处理的前缀并恢复构建
    sqlx::query("update request_analytics_pending_buckets set change_version=nextval('request_analytics_change_version')")
        .execute(&database.pool).await.unwrap();
    drop(worker);
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    let mut completed = false;
    for _ in 0..120 {
        worker.maintain(1).await.unwrap();
        let status = worker.status().await.unwrap();
        if status.pending_requests == 0 && status.pending_buckets == 0 {
            completed = true;
            break;
        }
    }
    assert!(completed);
    let result = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(result.requests.request_count, 3);
    assert_eq!(result.requests.total_tokens, 1140);
    let total:i64=sqlx::query_scalar("select sum((counts->>'request_count')::bigint)::bigint from request_analytics_1h where collection='global'").fetch_one(&database.pool).await.unwrap();
    assert_eq!(total, 3);
    database.close().await;
}

#[tokio::test]
async fn source_updates_do_not_wait_for_blocked_bucket_rebuild() {
    use sqlx::Connection;
    let Some(database) = TestDatabase::create("analytics_source_isolation").await else {
        return;
    };
    let start = Utc::now() - TimeDelta::hours(1);
    seed(&database.pool, "req_no_bucket_lock", start, &[]).await;
    drain_analytics(&database.pool).await;
    sqlx::query("update model_requests set total_tokens=900 where id='req_no_bucket_lock'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values(date_bin(interval '15 minutes',$1::timestamptz,timestamptz '2000-01-01 UTC'),now())")
        .bind(start).execute(&database.pool).await.unwrap();
    let mut blocker = sqlx::PgConnection::connect_with(&database.pool.connect_options())
        .await
        .unwrap();
    sqlx::raw_sql("begin; lock table request_analytics_15m in access exclusive mode")
        .execute(&mut blocker)
        .await
        .unwrap();
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    let task = tokio::spawn(async move { worker.maintain(1000).await });
    let mut projected = false;
    for _ in 0..100 {
        let tokens: i64 = sqlx::query_scalar(
            "select total_tokens from request_analytics_facts where id='req_no_bucket_lock'",
        )
        .fetch_one(&database.pool)
        .await
        .unwrap();
        if tokens == 900 {
            projected = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        projected,
        "fact transaction must commit before waiting on aggregation locks"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        sqlx::query("update model_requests set total_tokens=1200 where id='req_no_bucket_lock'")
            .execute(&database.pool),
    )
    .await
    .expect("source write must not wait for bucket rebuild")
    .unwrap();
    sqlx::query("rollback").execute(&mut blocker).await.unwrap();
    task.await.unwrap().unwrap();
    drain_analytics(&database.pool).await;
    let result = observability_repository(&database.pool)
        .usage_summary(
            ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::hours(1))
                .unwrap(),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.requests.total_tokens, 1200);
    database.close().await;
}

#[tokio::test]
async fn backfill_coverage_uses_contiguous_cursor_instead_of_old_corrected_facts() {
    let Some(database) = TestDatabase::create("analytics_partial_coverage").await else {
        return;
    };
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    for (id, age) in [
        ("coverage_old", 480),
        ("coverage_gap", 240),
        ("coverage_recent_b", 2),
        ("coverage_recent_a", 1),
    ] {
        seed(&database.pool, id, now - TimeDelta::hours(age), &[]).await;
    }
    // 清空待处理队列后只修正最早的请求，验证中间的时间段仍需回填
    sqlx::query("delete from request_analytics_pending_requests")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("update model_requests set total_tokens=900 where id='coverage_old'")
        .execute(&database.pool)
        .await
        .unwrap();
    let worker =
        PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
    worker.maintain(2).await.unwrap();
    let status = worker.status().await.unwrap();
    assert!(status.building);
    assert_eq!(
        status.coverage_start,
        Some(now - TimeDelta::hours(2) + TimeDelta::microseconds(1))
    );
    let repo = observability_repository(&database.pool);
    let recent = repo
        .usage_summary(
            ObservabilityRange::new(now - TimeDelta::minutes(90), now).unwrap(),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(recent.requests.request_count, 1);
    assert_eq!(
        recent.analytics.state,
        gateway_admin::model::observability::AnalyticsState::Building
    );
    for range in [
        ObservabilityRange::new(now - TimeDelta::days(30), now - TimeDelta::days(15)).unwrap(),
        ObservabilityRange::new(now - TimeDelta::days(15), now).unwrap(),
    ] {
        assert!(
            repo.usage_summary(range, Default::default()).await.is_err(),
            "a corrected old fact cannot bridge an unprocessed historical gap"
        );
    }
    drain_analytics(&database.pool).await;
    let all = repo
        .usage_summary(
            ObservabilityRange::new(now - TimeDelta::days(30), now).unwrap(),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(all.requests.request_count, 4);
    assert_eq!(all.requests.total_tokens, 1260);
    database.close().await;
}

#[tokio::test]
async fn clean_aligned_statistics_do_not_access_facts_and_dirty_edges_are_disjoint() {
    use sqlx::Connection;
    let Some(database) = TestDatabase::create("analytics_fact_spans").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, minute) in [
        ("span_before", 2),
        ("span_left", 10),
        ("span_dirty", 20),
        ("span_clean", 40),
    ] {
        seed(&database.pool, id, start + TimeDelta::minutes(minute), &[]).await;
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let full = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let mut blocker = sqlx::PgConnection::connect_with(&database.pool.connect_options())
        .await
        .unwrap();
    sqlx::raw_sql("begin; lock table request_analytics_facts in access exclusive mode")
        .execute(&mut blocker)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        repo.usage_summary(full, Default::default()),
    )
    .await
    .expect("clean aligned aggregates must not acquire any facts lock")
    .unwrap();
    assert_eq!(result.requests.request_count, 4);
    let diagnostic = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        repo.usage_diagnostics(full, Default::default(), DiagnosticDimension::ApiKey, 2),
    )
    .await
    .expect("aligned TopN must not scan facts")
    .unwrap();
    assert_eq!(diagnostic.total_request_count, 4);
    sqlx::query("rollback").execute(&mut blocker).await.unwrap();
    sqlx::query("update request_analytics_facts set total_tokens=500 where id='span_dirty'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values($1,now()),($1+interval '15 minutes',now())").bind(start).execute(&database.pool).await.unwrap();
    let partial = ObservabilityRange::new(
        start + TimeDelta::minutes(5),
        start + TimeDelta::minutes(45),
    )
    .unwrap();
    let result = repo
        .usage_summary(partial, Default::default())
        .await
        .unwrap();
    assert_eq!(result.requests.request_count, 3);
    assert_eq!(result.requests.total_tokens, 740);
    let diagnostic = repo
        .usage_diagnostics(partial, Default::default(), DiagnosticDimension::ApiKey, 2)
        .await
        .unwrap();
    assert_eq!(diagnostic.total_request_count, 3);
    assert_eq!(diagnostic.items[0].total_tokens, 740);
    // 与读取器相同的参数化段扫描形状必须保留 started_at 索引条件
    let mut transaction = database.pool.begin().await.unwrap();
    sqlx::query("set local enable_seqscan=off")
        .execute(&mut *transaction)
        .await
        .unwrap();
    let plan:serde_json::Value=sqlx::query_scalar("explain (analyze,buffers,format json) select fact.id from unnest($1::timestamptz[],$2::timestamptz[]) span(start_at,end_at) cross join lateral (select mr.id from request_analytics_facts mr where mr.started_at>=span.start_at and mr.started_at<span.end_at offset 0) fact")
        .bind(vec![start+TimeDelta::minutes(5),start+TimeDelta::minutes(15)]).bind(vec![start+TimeDelta::minutes(15),start+TimeDelta::minutes(30)])
        .fetch_one(&mut *transaction).await.unwrap();
    let plan = plan.to_string();
    assert!(
        plan.contains("Index Cond")
            && plan.contains("span.start_at")
            && plan.contains("span.end_at"),
        "fact intervals must remain index bounds: {plan}"
    );
    transaction.rollback().await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn persisted_histograms_merge_long_tails_and_distinguish_empty_from_zero() {
    let Some(database) = TestDatabase::create("analytics_histograms").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let samples = [
        0_i64,
        0,
        1,
        2,
        17,
        30_000,
        1_000_000_000,
        1_000_000_000_000_000,
    ];
    for (index, value) in samples.into_iter().enumerate() {
        let id = format!("hist_{index}");
        seed(
            &database.pool,
            &id,
            start + TimeDelta::minutes(index as i64 * 5),
            &["hist_group"],
        )
        .await;
        sqlx::query("update model_requests set request_observation_json=jsonb_set(request_observation_json,'{timings,local}',jsonb_build_object('latencyMs',$2::bigint,'firstTokenMs',0)) where id=$1").bind(id).bind(value).execute(&database.pool).await.unwrap();
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let approximate = repo
        .usage_insights_observation(
            range,
            Default::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .unwrap();
    let exact = repo
        .usage_insights_observation(
            range,
            UsageRecordFilter {
                search: Some("model_".to_owned()),
                ..Default::default()
            },
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .unwrap();
    assert!(approximate.analytics.percentiles_approximate);
    assert!(!exact.analytics.percentiles_approximate);
    assert_eq!(approximate.requests.latency_count, 8);
    assert_eq!(
        approximate.requests.latency_sum_ms,
        exact.requests.latency_sum_ms
    );
    for (actual, reference) in [
        (
            approximate.requests.latency_percentiles.p50_ms,
            exact.requests.latency_percentiles.p50_ms,
        ),
        (
            approximate.requests.latency_percentiles.p95_ms,
            exact.requests.latency_percentiles.p95_ms,
        ),
        (
            approximate.requests.latency_percentiles.p99_ms,
            exact.requests.latency_percentiles.p99_ms,
        ),
    ] {
        let actual = actual.unwrap().as_f64();
        let reference = reference.unwrap().as_f64();
        assert!((actual - reference).abs() <= reference * 0.03);
    }
    let zero = repo
        .usage_insights_observation(
            ObservabilityRange::new(start, start + TimeDelta::minutes(10)).unwrap(),
            Default::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .unwrap();
    assert_eq!(
        zero.requests.latency_percentiles.p95_ms.unwrap().as_f64(),
        0.0
    );
    let empty = repo
        .usage_insights_observation(
            ObservabilityRange::new(start + TimeDelta::hours(2), start + TimeDelta::hours(3))
                .unwrap(),
            Default::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .unwrap();
    assert!(empty.requests.latency_percentiles.p95_ms.is_none());
    database.close().await;
}

#[tokio::test]
async fn source_deletions_do_not_block_worker_publication() {
    use sqlx::Connection;
    for backfill in [false, true] {
        let Some(database) = TestDatabase::create("analytics_delete_publication").await else {
            return;
        };
        let start = Utc::now() - TimeDelta::hours(1);
        seed(&database.pool, "delete_a", start, &[]).await;
        seed(&database.pool, "delete_b", start, &[]).await;
        drain_analytics(&database.pool).await;
        sqlx::query("update model_requests set total_tokens=240 where id='delete_b'")
            .execute(&database.pool)
            .await
            .unwrap();
        if backfill {
            sqlx::query("update request_analytics_build_state set backfill_complete=false,backfill_cursor_started_at=null,backfill_cursor_id=null")
                .execute(&database.pool).await.unwrap();
        }
        let mut source = sqlx::PgConnection::connect_with(&database.pool.connect_options())
            .await
            .unwrap();
        sqlx::raw_sql("begin;delete from model_requests where id='delete_a'")
            .execute(&mut source)
            .await
            .unwrap();
        let worker =
            PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
        // 源删除只登记待处理版本，不持有统计发布行，Worker 可以独立完成发布
        tokio::time::timeout(std::time::Duration::from_secs(2), worker.maintain(10))
            .await
            .expect("source deletion must not block analytics publication")
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            sqlx::query("delete from model_requests where id='delete_b'").execute(&mut source),
        )
        .await
        .expect("source deletion cannot wait for worker ACK")
        .expect("source deletion cannot be a deadlock victim");
        sqlx::query("commit").execute(&mut source).await.unwrap();
        drain_analytics(&database.pool).await;
        let remaining: i64 = sqlx::query_scalar("select count(*) from request_analytics_facts")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
        database.close().await;
    }
}

#[tokio::test]
async fn worker_skips_locked_versions_and_preserves_a_concurrent_source_deletion() {
    use sqlx::Connection;
    for backfill in [false, true] {
        let Some(database) = TestDatabase::create("analytics_locked_ack").await else {
            return;
        };
        let start = Utc::now() - TimeDelta::hours(1);
        seed(&database.pool, "locked_ack", start, &[]).await;
        drain_analytics(&database.pool).await;
        sqlx::query("update model_requests set total_tokens=240 where id='locked_ack'")
            .execute(&database.pool)
            .await
            .unwrap();
        if backfill {
            sqlx::query("update request_analytics_build_state set backfill_complete=false,backfill_cursor_started_at=null,backfill_cursor_id=null")
                .execute(&database.pool).await.unwrap();
        }
        let mut source = sqlx::PgConnection::connect_with(&database.pool.connect_options())
            .await
            .unwrap();
        sqlx::raw_sql("begin;update model_requests set total_tokens=360 where id='locked_ack'")
            .execute(&mut source)
            .await
            .unwrap();
        let new_version: i64 = sqlx::query_scalar("select change_version from request_analytics_pending_requests where request_id='locked_ack'")
            .fetch_one(&mut source).await.unwrap();
        let worker =
            PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
        let cycle = RequestAnalyticsCycle::default();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), cycle.run(&worker))
            .await
            .expect("ACK must skip the source transaction's row lock")
            .unwrap();
        // 尾批有未确认版本时本轮只投影一次，不能在源事务提交前反复重放
        assert_eq!(result.projected_requests, 1);
        sqlx::raw_sql("delete from model_requests where id='locked_ack';commit")
            .execute(&mut source)
            .await
            .unwrap();
        let pending: i64 = sqlx::query_scalar("select change_version from request_analytics_pending_requests where request_id='locked_ack'")
            .fetch_one(&database.pool).await.expect("new source version cannot be acknowledged by old projection");
        assert!(pending > new_version);
        drain_analytics(&database.pool).await;
        assert_eq!(worker.status().await.unwrap().pending_requests, 0);
        let remaining: i64 = sqlx::query_scalar("select count(*) from request_analytics_facts")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
        database.close().await;
    }
}

#[tokio::test]
async fn committed_queue_versions_skip_old_ack_and_replay_without_losing_contributions() {
    use sqlx::Connection;
    for backfill in [false, true] {
        let Some(database) = TestDatabase::create("analytics_committed_ack").await else {
            return;
        };
        let start = Utc::now() - TimeDelta::hours(1);
        seed(&database.pool, "committed_ack", start, &[]).await;
        drain_analytics(&database.pool).await;
        sqlx::query("update model_requests set total_tokens=240 where id='committed_ack'")
            .execute(&database.pool)
            .await
            .unwrap();
        if backfill {
            sqlx::query("update request_analytics_build_state set backfill_complete=false,backfill_cursor_started_at=null,backfill_cursor_id=null")
                .execute(&database.pool).await.unwrap();
        }
        let mut publication = sqlx::PgConnection::connect_with(&database.pool.connect_options())
            .await
            .unwrap();
        let publication_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut publication)
            .await
            .unwrap();
        // 只锁发布行、不修改版本，让 Worker 建立旧快照后停在 ACK 之前
        sqlx::raw_sql("begin;select singleton from request_analytics_build_state for update")
            .execute(&mut publication)
            .await
            .unwrap();
        let worker =
            PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
        let running = tokio::spawn(async move { worker.maintain(10).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where wait_event_type='Lock' and $1=any(pg_blocking_pids(pid)) and query like 'update request_analytics_build_state%')")
                    .bind(publication_pid).fetch_one(&database.pool).await.unwrap();
                if waiting { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("worker reached publication with its old queue snapshot");
        // 源事务在 ACK 前已经提交，区别于 SKIP LOCKED 可以跳过的未提交版本
        sqlx::query("update model_requests set total_tokens=360 where id='committed_ack'")
            .execute(&database.pool)
            .await
            .unwrap();
        let committed_version: i64 = sqlx::query_scalar("select change_version from request_analytics_pending_requests where request_id='committed_ack'")
            .fetch_one(&database.pool).await.unwrap();
        sqlx::query("commit")
            .execute(&mut publication)
            .await
            .unwrap();
        // 已提交的新版本不能让整批投影回滚，旧版本 ACK 不匹配并保留给下一轮重放
        let maintenance = running
            .await
            .unwrap()
            .expect("committed queue versions cannot abort the projected batch");
        assert_eq!(maintenance.projected_requests, 1);
        let preserved: (i64, i64) = sqlx::query_as("select pending.change_version,facts.total_tokens from request_analytics_pending_requests pending join request_analytics_facts facts on facts.id=pending.request_id where pending.request_id='committed_ack'")
            .fetch_one(&database.pool).await.unwrap();
        assert_eq!(preserved, (committed_version, 240));
        drain_analytics(&database.pool).await;
        let summary = observability_repository(&database.pool)
            .usage_summary(
                ObservabilityRange::new(
                    start - TimeDelta::minutes(1),
                    start + TimeDelta::minutes(1),
                )
                .unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(summary.requests.request_count, 1);
        assert_eq!(summary.requests.total_tokens, 360);
        database.close().await;
    }
}

#[tokio::test]
async fn parent_cascades_and_ops_deletions_publish_statistics_asynchronously() {
    let Some(database) = TestDatabase::create("analytics_cascade_generation").await else {
        return;
    };
    let start = Utc::now() - TimeDelta::hours(1);
    for id in ["cascade_a", "cascade_b", "ops_survivor"] {
        seed(&database.pool, id, start, &[]).await;
        sqlx::query("insert into ops_events(id,model_request_id,attempt_index,level,component,operation,failure_kind,status_code,message,created_at) values($1,$2,1,'warning','routing','responses','rate_limited',429,'synthetic',$3)")
            .bind(format!("event_{id}")).bind(id).bind(start).execute(&database.pool).await.unwrap();
    }
    drain_analytics(&database.pool).await;
    let before: i64 = sqlx::query_scalar("select generation from request_analytics_build_state")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    sqlx::query("delete from model_requests where id in ('cascade_a','cascade_b')")
        .execute(&database.pool)
        .await
        .unwrap();
    let after: i64 = sqlx::query_scalar("select generation from request_analytics_build_state")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "source cleanup keeps the published generation"
    );
    let repo = observability_repository(&database.pool);
    let range =
        ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::minutes(5))
            .unwrap();
    let published = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(published.requests.request_count, 3);
    assert_eq!(published.attempts.failure_count, 3);
    drain_analytics(&database.pool).await;
    sqlx::query("update ops_events set failure_kind='authentication',status_code=401 where id='event_ops_survivor'")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let changed = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(changed.attempts.auth_failure_count, 1);
    assert_eq!(changed.attempts.rate_limited_count, 0);
    let before: i64 = sqlx::query_scalar("select generation from request_analytics_build_state")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    sqlx::query("delete from ops_events where id='event_ops_survivor'")
        .execute(&database.pool)
        .await
        .unwrap();
    let after: i64 = sqlx::query_scalar("select generation from request_analytics_build_state")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(after, before);
    let pending = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(pending.requests.request_count, 1);
    assert_eq!(pending.attempts.auth_failure_count, 1);
    drain_analytics(&database.pool).await;
    let deleted = repo.usage_summary(range, Default::default()).await.unwrap();
    assert_eq!(deleted.requests.request_count, 1);
    assert_eq!(deleted.attempts.failure_count, 0);
    database.close().await;
}

#[tokio::test]
async fn source_move_then_delete_keeps_the_published_bucket_until_projection() {
    assert_moved_deletion_converges(false).await;
}

#[tokio::test]
async fn unacknowledged_move_then_delete_keeps_the_published_bucket_until_projection() {
    assert_moved_deletion_converges(true).await;
}

async fn assert_moved_deletion_converges(project_without_ack: bool) {
    let Some(database) = TestDatabase::create("analytics_moved_delete").await else {
        return;
    };
    let old = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let moved = old - TimeDelta::hours(1);
    seed(
        &database.pool,
        "moved_delete",
        old + TimeDelta::minutes(1),
        &[],
    )
    .await;
    drain_analytics(&database.pool).await;
    if project_without_ack {
        // 连续源变更仍只占一个队列位置，ACK 必须比较精确版本
        sqlx::query("update model_requests set total_tokens=240 where id='moved_delete'")
            .execute(&database.pool)
            .await
            .unwrap();
    }
    sqlx::query("update model_requests set started_at=$1 where id='moved_delete'")
        .bind(moved + TimeDelta::minutes(1))
        .execute(&database.pool)
        .await
        .unwrap();
    if project_without_ack {
        let mut lock = database.pool.begin().await.unwrap();
        sqlx::query("select request_id from request_analytics_pending_requests where request_id='moved_delete' for update")
            .fetch_one(&mut *lock).await.unwrap();
        let worker =
            PgRequestAnalyticsRepository::new(database.pool.clone(), observability_query_budget());
        worker.maintain(10).await.unwrap();
        lock.commit().await.unwrap();
    }
    let projected: DateTime<Utc> = sqlx::query_scalar(
        "select started_at from request_analytics_facts where id='moved_delete'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    let visible_bucket = if project_without_ack { moved } else { old };
    assert_eq!(projected, visible_bucket + TimeDelta::minutes(1));
    sqlx::query("delete from model_requests where id='moved_delete'")
        .execute(&database.pool)
        .await
        .unwrap();
    let repo = observability_repository(&database.pool);
    let range =
        ObservabilityRange::new(visible_bucket, visible_bucket + TimeDelta::minutes(15)).unwrap();
    assert_eq!(
        repo.usage_summary(range, Default::default())
            .await
            .unwrap()
            .requests
            .request_count,
        1,
        "published facts stay readable until their deletion is projected"
    );
    drain_analytics(&database.pool).await;
    for start in [old, moved] {
        let range = ObservabilityRange::new(start, start + TimeDelta::minutes(15)).unwrap();
        assert_eq!(
            repo.usage_summary(range, Default::default())
                .await
                .unwrap()
                .requests
                .request_count,
            0
        );
    }
    database.close().await;
}

#[tokio::test]
async fn ranked_buckets_preserve_top100_denominators_filters_and_dirty_boundaries() {
    let Some(database) = TestDatabase::create("analytics_ranked_bucket_boundaries").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed(
        &database.pool,
        "rank_template",
        start - TimeDelta::days(1),
        &[],
    )
    .await;
    sqlx::query("insert into model_requests select cloned.* from model_requests template cross join generate_series(1,120) entity cross join unnest(array[-5,5,20,35,50,65,80,95,110,125,140,155,170,185]) minute cross join lateral generate_series(1,entity%4+1) copy cross join lateral jsonb_populate_record(null::model_requests,to_jsonb(template)||jsonb_build_object('id','rank_'||entity||'_'||minute||'_'||copy,'client_api_key_ref','key_rank_'||lpad(entity::text,4,'0'),'provider_account_ref','account_rank_'||lpad(entity::text,4,'0'),'started_at',$1::timestamptz + minute*interval '1 minute','completed_at',$1::timestamptz+(minute+1)*interval '1 minute','recovery_lease_expires_at',$1::timestamptz+(minute+2)*interval '1 minute','downstream_committed_at',$1::timestamptz+(minute+1)*interval '1 minute','outcome',case when minute in(20,35,80,140) then 'failed' else 'succeeded' end,'client_status_code',case when minute in(20,35,80,140) then 500 else 200 end,'recovered_at',case when minute=35 then $1::timestamptz+interval '1 day' end,'recovery_request_id',case when minute=35 then 'rank_template' end,'recovery_attempt_count',case when minute=35 then 1 else 0 end,'request_observation_json',template.request_observation_json || case when minute=35 then jsonb_build_object('recovery',jsonb_build_object('retryDelayMs',0,'totalLatencyMs',1)) else '{}'::jsonb end)) cloned where template.id='rank_template'")
        .bind(start).execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    // 同一小时的两个 dirty quarter 必须回退事实，另一个完整干净小时仍使用 hour 汇总
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values($1,now()),($1+interval '1 hour',now()),($1+interval '90 minutes',now())")
        .bind(start).execute(&database.pool).await.unwrap();
    let range = ObservabilityRange::new(
        start + TimeDelta::minutes(5),
        start + TimeDelta::minutes(185),
    )
    .unwrap();
    let repo = observability_repository(&database.pool);
    for dimension in [DiagnosticDimension::ApiKey, DiagnosticDimension::Account] {
        let column = if dimension == DiagnosticDimension::ApiKey {
            "client_api_key_ref"
        } else {
            "provider_account_ref"
        };
        for outcome in [None, Some("failed")] {
            let filter = UsageRecordFilter {
                outcome: outcome.map(str::to_owned),
                ..Default::default()
            };
            let result = repo
                .usage_diagnostics(range, filter, dimension, 100)
                .await
                .unwrap();
            // 请求分母包含失败，Token 只累计本用例中已成功完整交付的用量事实
            let statement = format!(
                "select {column},count(*)::bigint,sum(case when outcome='succeeded' then total_tokens else 0 end)::bigint,sum(count(*)) over()::bigint from request_analytics_facts where started_at >= $1 and started_at < $2 and recovered_at is null and ($3::text is null or outcome=$3) group by {column} order by count(*) desc,{column} limit 100"
            );
            let expected: Vec<(String, i64, i64, i64)> =
                sqlx::query_as(sqlx::AssertSqlSafe(statement))
                    .bind(range.start)
                    .bind(range.end)
                    .bind(outcome)
                    .fetch_all(&database.pool)
                    .await
                    .unwrap();
            assert_eq!(result.items.len(), 100);
            assert_eq!(result.total_request_count, expected[0].3 as u64);
            for (actual, expected) in result.items.iter().zip(&expected) {
                assert_eq!(
                    (&actual.key, actual.request_count, actual.total_tokens),
                    (&expected.0, expected.1 as u64, expected.2 as u64)
                );
            }
        }
    }
    database.close().await;
}

#[tokio::test]
async fn clean_complete_hours_do_not_wait_for_unused_quarter_storage() {
    let Some(database) = TestDatabase::create("analytics_unused_quarters").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed(
        &database.pool,
        "hour_only",
        start + TimeDelta::minutes(1),
        &[],
    )
    .await;
    drain_analytics(&database.pool).await;
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let mut blocker = database.pool.begin().await.unwrap();
    // 模拟另一个事务维护不需要的十五分钟表，完整小时查询不应等待该表的锁
    sqlx::query("lock table request_analytics_15m in access exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let repo = observability_repository(&database.pool);
    let summary = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        repo.usage_summary(range, Default::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(summary.requests.request_count, 1);
    let diagnostics = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        repo.usage_diagnostics(range, Default::default(), DiagnosticDimension::ApiKey, 100),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(diagnostics.total_request_count, 1);
    assert_eq!(diagnostics.items[0].request_count, 1);
    blocker.rollback().await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn daily_rank_counts_follow_rebuilds_rollbacks_deletions_and_dirty_days() {
    let Some(database) = TestDatabase::create("analytics_daily_rank_counts").await else {
        return;
    };
    let day = DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, minutes) in [("daily_a", 1), ("daily_b", 721), ("daily_next", 1441)] {
        seed(&database.pool, id, day + TimeDelta::minutes(minutes), &[]).await;
    }
    drain_analytics(&database.pool).await;
    let totals: Vec<i64> = sqlx::query_scalar("select request_count from request_analytics_1d_counts where collection='key' order by bucket_start")
        .fetch_all(&database.pool).await.unwrap();
    assert_eq!(totals, vec![2, 1]);
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(day, day + TimeDelta::days(1)).unwrap();
    assert_eq!(
        repo.usage_diagnostics(range, Default::default(), DiagnosticDimension::ApiKey, 100)
            .await
            .unwrap()
            .total_request_count,
        2
    );
    // 同值重放与事务回滚不能改变日计数，小时数据与派生计数共同提交
    sqlx::query("update request_analytics_1h set counts=counts where collection='key'")
        .execute(&database.pool)
        .await
        .unwrap();
    let mut rollback = database.pool.begin().await.unwrap();
    sqlx::query("delete from request_analytics_1h where collection='key'")
        .execute(&mut *rollback)
        .await
        .unwrap();
    rollback.rollback().await.unwrap();
    let after: Vec<i64> = sqlx::query_scalar("select request_count from request_analytics_1d_counts where collection='key' order by bucket_start")
        .fetch_all(&database.pool).await.unwrap();
    assert_eq!(after, totals);
    // 删除最后一条该日贡献时，派生行也随小时重建移除
    sqlx::query("delete from model_requests where id='daily_next'")
        .execute(&database.pool)
        .await
        .unwrap();
    drain_analytics(&database.pool).await;
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from request_analytics_1d_counts where collection='key'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);
    // 模拟未发布日状态与任意 dirty quarter，查询必须从干净小时和事实重建完整分母
    sqlx::query(
        "update request_analytics_1d_counts set request_count=999999 where collection='key'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values($1,now())")
        .bind(day).execute(&database.pool).await.unwrap();
    let dirty = repo
        .usage_diagnostics(range, Default::default(), DiagnosticDimension::ApiKey, 100)
        .await
        .unwrap();
    assert_eq!(dirty.total_request_count, 2);
    assert_eq!(dirty.items[0].request_count, 2);
    database.close().await;
}

#[tokio::test]
async fn insights_concurrency_counts_logical_request_overlap_once_per_bucket() {
    let Some(database) = TestDatabase::create("analytics_concurrency").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (id, from, to) in [
        // 同刻交接与分桶边界重合，零时长请求不计入两侧的峰值
        ("concurrency_finish_a", -60, Some(-45)),
        ("concurrency_finish_b", -60, Some(-45)),
        ("concurrency_start_a", -45, Some(-30)),
        ("concurrency_start_b", -45, Some(-30)),
        ("concurrency_start_c", -45, Some(-30)),
        ("concurrency_instant_at_boundary", -45, Some(-45)),
        ("concurrency_serial_a", 1, Some(4)),
        ("concurrency_serial_b", 4, Some(6)),
        ("concurrency_cross_bucket", 10, Some(25)),
        ("concurrency_overlap", 12, Some(14)),
        ("concurrency_running", 30, None),
        ("concurrency_xai", 5, Some(20)),
        ("concurrency_instant", 7, Some(7)),
    ] {
        seed(&database.pool, id, start, &[]).await;
        sqlx::query("update model_requests set started_at=$2,completed_at=$3,recovery_lease_expires_at=$2+interval '1 hour',provider_kind=case when id='concurrency_xai' then 'xai' else 'openai' end,provider_account_ref='account_concurrency',upstream_transport='http_sse',upstream_send_state='sent',attempt_count=case when id='concurrency_serial_a' then 3 else 1 end,outcome=case when $3 is null then 'running' else 'succeeded' end where id=$1")
            .bind(id)
            .bind(start + TimeDelta::minutes(from))
            .bind(to.map(|minute| start + TimeDelta::minutes(minute)))
            .execute(&database.pool)
            .await
            .unwrap();
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    use gateway_admin::model::observability::Granularity::{FifteenMinutes, Hour};

    // 只补录调度槽位时，明细应更新，两种粒度的统计桶均不应重写
    let versions = || {
        sqlx::query_scalar::<_, String>(
            "select xmin::text from request_analytics_15m
             union select xmin::text from request_analytics_1h order by 1",
        )
        .fetch_all(&database.pool)
    };
    let before = versions().await.unwrap();
    assert!(!before.is_empty());
    sqlx::query(
        r#"update model_requests set request_observation_json=jsonb_set(
              request_observation_json,'{scheduling}','{"capacityUsedSlots":79,"capacityTotalSlots":96}')
           where id='concurrency_serial_a'"#,
    )
    .execute(&database.pool)
    .await
    .unwrap();
    drain_analytics(&database.pool).await;
    let detail = repo
        .usage_record_detail("concurrency_serial_a")
        .await
        .unwrap();
    assert_eq!(detail.request.capacity_used_slots, Some(79));
    assert_eq!(detail.request.capacity_total_slots, Some(96));
    assert_eq!(versions().await.unwrap(), before);

    for (provider, from, to, granularity, expected) in [
        (
            Some("openai"),
            0,
            60,
            FifteenMinutes,
            vec![(0.8, 2), (2.0 / 3.0, 1), (1.0, 1), (1.0, 1)],
        ),
        (Some("openai"), 0, 10, FifteenMinutes, vec![(0.5, 1)]),
        (Some("openai"), 4, 6, FifteenMinutes, vec![(1.0, 1)]),
        (Some("openai"), 7, 8, FifteenMinutes, vec![(0.0, 0)]),
        (Some("openai"), 25, 30, FifteenMinutes, vec![(0.0, 0)]),
        (Some("openai"), 30, 32, FifteenMinutes, vec![(1.0, 1)]),
        (
            Some("openai"),
            3,
            17,
            FifteenMinutes,
            vec![(5.0 / 6.0, 2), (1.0, 1)],
        ),
        (Some("openai"), 35, 40, FifteenMinutes, vec![(1.0, 1)]),
        (Some("openai"), -15, 0, FifteenMinutes, vec![(0.0, 0)]),
        (
            Some("openai"),
            -60,
            -30,
            FifteenMinutes,
            vec![(2.0, 2), (3.0, 3)],
        ),
        (Some("openai"), 0, 60, Hour, vec![(13.0 / 15.0, 2)]),
        (
            Some("xai"),
            0,
            60,
            FifteenMinutes,
            vec![(2.0 / 3.0, 1), (1.0 / 3.0, 1), (0.0, 0), (0.0, 0)],
        ),
        (
            Some("xai"),
            10,
            17,
            FifteenMinutes,
            vec![(1.0, 1), (1.0, 1)],
        ),
        (
            None,
            0,
            60,
            FifteenMinutes,
            vec![(22.0 / 15.0, 3), (1.0, 2), (1.0, 1), (1.0, 1)],
        ),
    ] {
        let insights = repo
            .usage_insights_observation(
                ObservabilityRange::new(
                    start + TimeDelta::minutes(from),
                    start + TimeDelta::minutes(to),
                )
                .unwrap(),
                UsageRecordFilter {
                    provider_kind: provider.map(str::to_owned),
                    ..Default::default()
                },
                granularity,
                true,
            )
            .await
            .unwrap();
        let without_concurrency = repo
            .usage_insights_observation(
                ObservabilityRange::new(
                    start + TimeDelta::minutes(from),
                    start + TimeDelta::minutes(to),
                )
                .unwrap(),
                UsageRecordFilter {
                    provider_kind: provider.map(str::to_owned),
                    ..Default::default()
                },
                granularity,
                false,
            )
            .await
            .unwrap();
        assert!(without_concurrency.concurrency.is_empty());
        assert_eq!(
            without_concurrency.overview.requests,
            insights.overview.requests
        );
        assert_eq!(
            without_concurrency.overview.attempts,
            insights.overview.attempts
        );
        assert_eq!(without_concurrency.trend, insights.trend);
        assert_eq!(without_concurrency.costs, insights.costs);
        assert_eq!(insights.concurrency.len(), expected.len());
        for (point, (average, peak)) in insights.concurrency.iter().zip(expected) {
            assert!(
                (point.average_concurrency - average).abs() < 1e-10,
                "{provider:?} {from}..{to}: {point:?}"
            );
            assert_eq!(point.peak_concurrency, peak, "{provider:?} {from}..{to}");
        }
    }
    database.close().await;
}

#[tokio::test]
async fn insights_concurrency_weights_calendar_days_across_dst() {
    let Some(database) = TestDatabase::create("analytics_concurrency_days").await else {
        return;
    };
    let repo =
        observability_repository(&database.pool).with_timezone("America/New_York".parse().unwrap());
    for (date, hours) in [("2026-03-08T05:00:00Z", 23), ("2026-11-01T04:00:00Z", 25)] {
        let start = DateTime::parse_from_rfc3339(date)
            .unwrap()
            .with_timezone(&Utc);
        let next_day = start + TimeDelta::hours(hours);
        for (suffix, from, to) in [("completed", -1, Some(1)), ("running", 12, None)] {
            let id = format!("concurrency_{date}_{suffix}");
            seed(&database.pool, &id, start, &[]).await;
            sqlx::query("update model_requests set started_at=$2,completed_at=$3,recovery_lease_expires_at=$2+interval '2 days',outcome=case when $3 is null then 'running' else 'succeeded' end,requested_model_id=$4 where id=$1")
                .bind(id)
                .bind(start + TimeDelta::hours(from))
                .bind(to.map(|hour| start + TimeDelta::hours(hour)))
                .bind(date)
                .execute(&database.pool)
                .await
                .unwrap();
        }
        drain_analytics(&database.pool).await;
        let insights = repo
            .usage_insights_observation(
                ObservabilityRange::new(start, next_day + TimeDelta::hours(6)).unwrap(),
                UsageRecordFilter {
                    model: Some(date.to_owned()),
                    ..Default::default()
                },
                gateway_admin::model::observability::Granularity::Day,
                true,
            )
            .await
            .unwrap();
        assert_eq!(insights.concurrency.len(), 2);
        assert_eq!(insights.concurrency[0].bucket_start, start);
        assert!(
            (insights.concurrency[0].average_concurrency - (hours - 11) as f64 / hours as f64)
                .abs()
                < 1e-10
        );
        assert_eq!(insights.concurrency[0].peak_concurrency, 1);
        assert_eq!(insights.concurrency[1].bucket_start, next_day);
        assert_eq!(insights.concurrency[1].average_concurrency, 1.0);
        assert_eq!(insights.concurrency[1].peak_concurrency, 1);
    }
    database.close().await;
}

#[tokio::test]
async fn sql_edge_histograms_preserve_repeated_samples_and_power_of_two_boundaries() {
    let Some(database) = TestDatabase::create("analytics_sql_histogram_boundaries").await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (index, value) in [
        0_i64, 0, 1, 1, 1, 2, 2, 4, 8, 16, 31, 32, 32, 33, 64, 128, 1024, 1_048_576,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("sql_hist_{index}");
        seed(
            &database.pool,
            &id,
            start + TimeDelta::seconds(index as i64),
            &[],
        )
        .await;
        sqlx::query("update model_requests set request_observation_json=jsonb_set(request_observation_json,'{timings,local}',jsonb_build_object('latencyMs',$2::bigint,'firstTokenMs',0)) where id=$1")
            .bind(id).bind(value).execute(&database.pool).await.unwrap();
    }
    drain_analytics(&database.pool).await;
    let repo = observability_repository(&database.pool);
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let persisted = repo
        .usage_insights_observation(
            range,
            Default::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .unwrap()
        .overview;
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values($1,now())")
        .bind(start).execute(&database.pool).await.unwrap();
    let edge = repo
        .usage_insights_observation(
            range,
            Default::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .unwrap()
        .overview;
    assert_eq!(edge.requests, persisted.requests);
    assert_eq!(edge.attempts, persisted.attempts);
    database.close().await;
}
