//! 观测存储测试入口，以及查询范围、过滤与端口合同测试

mod metric;
mod projection;

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use chrono::{TimeDelta, Utc};
use gateway_admin::{
    model::{
        accounts::{AccountConcurrencyPage, AccountFreeze, AccountRuntimeSnapshot},
        observability as admin_observability,
        usage_data::ProviderScope,
    },
    ports::store::{
        AccountRuntimeStore, AdminStoreResult, ObservabilityStore as AdminObservabilityStore,
    },
};
use gateway_core::{
    account::{CredentialRevision, ProviderAccountId},
    provider_ports::{
        ProviderCooldown, ProviderCooldownPort, ProviderCooldownScope, ProviderScopedCooldown,
    },
};
use gateway_store::postgres::{
    DiagnosticDimension, ObservabilityPageSize, ObservabilityRange, OpsErrorFilter, OpsErrorQuery,
    PgObservabilityRepository, ProviderAccountUsageQuery, UsageRecordFilter, UsageRecordQuery,
};
use sqlx::PgPool;

use super::{
    TestDatabase, admin_observability_store, observability_query_budget, observability_repository,
};

#[test]
fn observability_range_rejects_empty_window() {
    let now = Utc::now();
    assert!(ObservabilityRange::new(now, now).is_err());
}

#[test]
fn observability_range_accepts_full_configured_retention_window() {
    let now = Utc::now();
    let range = ObservabilityRange::new(now - TimeDelta::days(730), now)
        .expect("store range must not truncate configured retention");

    assert_eq!(range.start, now - TimeDelta::days(730));
    assert_eq!(range.end, now);
}

#[test]
fn usage_outcome_filter_should_accept_bounded_unknown_values() {
    assert!(
        UsageRecordFilter {
            outcome: Some("provider_future_state".to_owned()),
            ..UsageRecordFilter::default()
        }
        .validate()
        .is_ok()
    );
    assert!(
        UsageRecordFilter {
            outcome: Some("a".repeat(257)),
            ..UsageRecordFilter::default()
        }
        .validate()
        .is_err()
    );
}

#[tokio::test]
async fn usage_detail_preserves_upstream_error_fields_without_exporting_other_body_fields() {
    let Some(database) = TestDatabase::create("usage_upstream_error").await else {
        return;
    };
    seed_observability_facts(&database.pool, Utc::now())
        .await
        .unwrap();
    let repository = observability_repository(&database.pool);
    let error = serde_json::json!({
        "code": "turn_rate_limit_exceeded", "type": "rate_limit_error",
        "message": "Codex is at capacity, please try again later", "param": "model",
        "unrelated": "private-diagnostic-value"
    });
    for body in [
        serde_json::json!({"type":"error", "error":error, "headers":{"Retry-After":"206", "Authorization":"private-header-value"}}),
        serde_json::json!({"type":"response.failed", "response":{"error":error}}),
    ] {
        let details =
            serde_json::json!({"upstream":body.to_string(), "redacted":false}).to_string();
        sqlx::query("update model_requests set error_details=$1, request_observation_json=jsonb_set(request_observation_json, '{error,retryAfterMs}', '206000'::jsonb) where id='req_observe_failed'")
            .bind(details).execute(&database.pool).await.unwrap();
        let detail = repository
            .usage_record_detail("req_observe_failed")
            .await
            .unwrap();
        assert_eq!(detail.request.retry_after_ms, Some(206_000));
        let upstream = detail.request.upstream_error.unwrap();
        assert_eq!(
            upstream,
            admin_observability::UsageUpstreamError {
                code: Some("turn_rate_limit_exceeded".to_owned()),
                error_type: Some("rate_limit_error".to_owned()),
                message: Some("Codex is at capacity, please try again later".to_owned()),
                param: Some("model".to_owned()),
                close_reason: None,
                last_event_type: None,
            }
        );
        assert_eq!(format!("{upstream:?}"), "UsageUpstreamError(<restricted>)");
    }
    database.close().await;
}

#[tokio::test]
async fn usage_error_origins_agree_for_saved_errors_without_failure_status() {
    use admin_observability::UsageErrorOrigin::{Unknown, Upstream};

    let Some(database) = TestDatabase::create("usage_error_origins").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    sqlx::query(
        "update model_requests
         set client_status_code = 200, upstream_status_code = 200, error_kind = 'unavailable',
             request_observation_json = jsonb_set(request_observation_json, '{error}',
               '{\"message\":\"Upstream error summary\",\"retryAfterMs\":30000}'::jsonb)
         where id = 'req_observe_failed'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let range =
        ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1)).unwrap();
    for (error, origin) in [
        (
            serde_json::json!({"message":"Upstream unavailable"}),
            Upstream,
        ),
        (serde_json::json!({"type":"server_error"}), Upstream),
        (
            serde_json::json!({"type":"server_error","message":"Upstream unavailable"}),
            Upstream,
        ),
        (serde_json::json!({"code":"server_error"}), Upstream),
        (
            serde_json::json!({"code":"","type":"","message":""}),
            Unknown,
        ),
        (
            serde_json::json!({"code":500,"type":null,"message":["Upstream unavailable"]}),
            Unknown,
        ),
        (serde_json::json!({"param":"model"}), Unknown),
        (
            serde_json::json!([{"message":"Upstream unavailable"}]),
            Unknown,
        ),
        (serde_json::Value::Null, Unknown),
    ] {
        for body in [
            serde_json::json!({"type":"error","error":error}),
            serde_json::json!({"type":"response.failed","response":{"error":error}}),
        ] {
            let details = serde_json::json!({"upstream":body.to_string()}).to_string();
            sqlx::query("update model_requests set error_details=$1 where id='req_observe_failed'")
                .bind(details)
                .execute(&database.pool)
                .await
                .unwrap();
            let page = repository
                .list_usage_records(UsageRecordQuery {
                    range,
                    filter: UsageRecordFilter::default(),
                    status: admin_observability::UsageRecordStatus::Error(Some(origin)),
                    current_page: 1,
                    page_size: ObservabilityPageSize::new(10).unwrap(),
                })
                .await
                .unwrap();
            let list = page
                .items
                .iter()
                .find(|item| item.id == "req_observe_failed")
                .unwrap();
            let detail = repository.usage_record_detail(&list.id).await.unwrap();
            assert_eq!(list.error_code, None);
            assert_eq!(detail.request.provider_error_code, None);
            assert_eq!(list.client_status_code, Some(200));
            assert_eq!(list.upstream_status_code, Some(200));
            let expected_message = error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty());
            assert_eq!(list.upstream_error_message.as_deref(), expected_message);
            assert_eq!(list.retry_after_ms, Some(30_000));
            assert_eq!(list.retry_after_ms, detail.request.retry_after_ms);
            assert_eq!(list.error_origin(), origin, "list: {body}");
            assert_eq!(detail.request.error_origin(), origin, "detail: {body}");
        }
    }
    database.close().await;
}

#[tokio::test]
async fn usage_error_origins_preserve_saved_failure_and_connection_boundaries() {
    use admin_observability::UsageErrorOrigin::{Connection, Proxy, Unknown, Upstream};

    let Some(database) = TestDatabase::create("usage_failure_origins").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    sqlx::query(
        "update model_requests set client_status_code = 500, error_details = null,
             request_observation_json = jsonb_set(request_observation_json, '{error}',
               '{\"message\":\"Request failed\"}'::jsonb)
         where id = 'req_observe_failed'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let repository = observability_repository(&database.pool);
    let range =
        ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1)).unwrap();
    for (kind, reason, continuation, status, origin) in [
        ("internal_error", None, None, None, Proxy),
        ("internal_error", None, None, Some(503_i32), Upstream),
        ("account_pool_quota_exhausted", None, None, None, Proxy),
        ("key_rate_limited", None, None, None, Proxy),
        ("key_concurrency_limited", None, None, None, Proxy),
        ("quota_exhausted", None, None, Some(429), Upstream),
        ("rate_limited", None, None, None, Unknown),
        ("message_too_big", None, None, None, Upstream),
        (
            "continuation_recovery_required",
            None,
            Some("transport_payload_too_large"),
            None,
            Proxy,
        ),
        (
            "upstream_unavailable",
            Some("broken_pipe"),
            None,
            Some(200),
            Connection,
        ),
        (
            "upstream_unavailable",
            Some("unexpected_binary_event"),
            None,
            Some(200),
            Upstream,
        ),
        (
            "upstream_unavailable",
            Some("local_close"),
            None,
            Some(200),
            Proxy,
        ),
        ("upstream_unavailable", None, None, Some(200), Unknown),
    ] {
        let transport = reason.map_or_else(
            || serde_json::json!({}),
            |reason| {
                serde_json::json!({
                    "connection":{"id":"conn-failed","exitReason":reason,"ageMs":100,"idleMs":0}
                })
            },
        );
        let continuation = continuation.map_or_else(
            || serde_json::json!({}),
            |reason| serde_json::json!({"unavailableReason":reason}),
        );
        sqlx::query(
            "update model_requests set error_kind = $1, upstream_status_code = $2,
                 request_observation_json = request_observation_json || jsonb_build_object(
                   'transport', $3::jsonb, 'continuation', $4::jsonb)
             where id = 'req_observe_failed'",
        )
        .bind(kind)
        .bind(status)
        .bind(transport)
        .bind(&continuation)
        .execute(&database.pool)
        .await
        .unwrap();
        let page = repository
            .list_usage_records(UsageRecordQuery {
                range,
                filter: UsageRecordFilter::default(),
                status: admin_observability::UsageRecordStatus::Error(Some(origin)),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .unwrap();
        let list = page
            .items
            .iter()
            .find(|item| item.id == "req_observe_failed")
            .unwrap();
        let detail = repository.usage_record_detail(&list.id).await.unwrap();
        assert_eq!(
            list.error_origin(),
            origin,
            "list: {kind} / {reason:?} / {continuation} / {status:?}"
        );
        assert_eq!(
            detail.request.error_origin(),
            origin,
            "detail: {kind} / {reason:?} / {continuation} / {status:?}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn usage_error_facts_preserve_recovery_and_validate_saved_close_frames() {
    let Some(database) = TestDatabase::create("usage_error_facts").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    let range =
        ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1)).unwrap();
    let repository = observability_repository(&database.pool);
    let saved =
        |frame: serde_json::Value| serde_json::json!({"upstream": frame.to_string()}).to_string();
    for (details, close_code) in [
        (
            Some(saved(
                serde_json::json!({"type":"websocket.close","code":1012,"reason":"opaque reason"}),
            )),
            Some(1012),
        ),
        (
            Some(saved(serde_json::json!({"type":"error","code":1012}))),
            None,
        ),
        (
            Some(saved(
                serde_json::json!({"type":"websocket.close","code":70000}),
            )),
            None,
        ),
        (
            Some(saved(
                serde_json::json!({"type":"websocket.close","code":null}),
            )),
            None,
        ),
        (
            Some(saved(
                serde_json::json!({"type":"websocket.close","code":"1012"}),
            )),
            None,
        ),
        (
            Some(saved(
                serde_json::json!({"type":"websocket.close","code":1012.5}),
            )),
            None,
        ),
        (
            Some(saved(
                serde_json::json!([{"type":"websocket.close","code":1012}]),
            )),
            None,
        ),
        (
            Some(saved(serde_json::json!([
                {"type":"websocket.close","code":1012},
                {"type":"websocket.close","code":1013},
            ]))),
            None,
        ),
        (
            Some(serde_json::json!({"upstream":"not json"}).to_string()),
            None,
        ),
        (
            Some(
                serde_json::json!({"upstream":{"type":"websocket.close","code":1012}}).to_string(),
            ),
            None,
        ),
        (Some("plain-text error".to_owned()), None),
        (None, None),
    ] {
        sqlx::query(
            "update model_requests
             set error_kind = 'continuation_recovery_required', error_details = $1,
                 client_status_code = 503, upstream_status_code = 429,
                 recovery_request_id = 'req_observe_success', recovered_at = $2,
                 continuation_requested = true, continuation_affinity_hash = repeat('a', 64), recovery_attempt_count = 1,
                 request_observation_json = request_observation_json || jsonb_build_object(
                   'continuation', jsonb_build_object('unavailableReason', 'reused_connection_lost', 'previousResponseIdHash', repeat('b',64)),
                   'recovery', jsonb_build_object('retryDelayMs', 4000, 'totalLatencyMs', 8000),
                   'transport', jsonb_build_object('connection', jsonb_build_object('id', 'conn-preview', 'exitReason', 'max_age_expired', 'ageMs', 3300000, 'idleMs', 0)))
             where id = 'req_observe_failed'",
        ).bind(details).bind(now).execute(&database.pool).await.unwrap();
        super::drain_analytics(&database.pool).await;
        let page = repository
            .list_usage_records(UsageRecordQuery {
                status: admin_observability::UsageRecordStatus::All,
                range,
                filter: UsageRecordFilter::default(),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .expect("list with saved error facts");
        let record = page
            .items
            .iter()
            .find(|record| record.id == "req_observe_failed")
            .unwrap();
        assert_eq!(record.websocket_close_code, close_code);
        assert!(!record.has_upstream_error);
        assert_eq!(record.client_status_code, Some(503));
        assert_eq!(record.upstream_status_code, Some(429));
        assert_eq!(
            record.error_kind.as_deref(),
            Some("continuation_recovery_required")
        );
        assert_eq!(
            record.continuation_unavailable_reason.as_deref(),
            Some("reused_connection_lost")
        );
        assert_eq!(
            record.upstream_connection_exit_reason.as_deref(),
            Some("max_age_expired")
        );
        assert!(record.recovered);
        assert_eq!(record.outcome, admin_observability::RequestOutcome::Failed);
        let detail = repository
            .usage_record_detail(&record.id)
            .await
            .expect("detail with saved error facts");
        assert_eq!(detail.request.websocket_close_code, close_code);
        let close_reason = detail
            .request
            .upstream_error
            .as_ref()
            .and_then(|error| error.close_reason.as_deref());
        assert_eq!(record.upstream_error_message.as_deref(), close_reason);
        assert!(detail.request.recovered);
        assert_eq!(
            detail.request.continuation_unavailable_reason,
            record.continuation_unavailable_reason
        );
        assert_eq!(
            detail.request.upstream_connection_exit_reason,
            record.upstream_connection_exit_reason
        );
    }
    database.close().await;
}

#[tokio::test]
async fn output_throughput_uses_official_response_duration_without_local_fallback() {
    let Some(database) = TestDatabase::create("output_throughput_official_duration").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let store = admin_observability_store(&database.pool);
    let admin_range = admin_observability::TimeRange::new(range.start, range.end).unwrap();

    // 官方输出已包含推理量；本地总耗时和首字不能改变速率，也不能补齐上游耗时
    for (first_token, latency, upstream, output, expected) in [
        (
            Some(14_238_i64),
            Some(15_604_i64),
            Some(7_000_i64),
            Some(112_i64),
            Some(16),
        ),
        (None, Some(15_604), Some(7_000), Some(112), Some(16)),
        (Some(15_603), Some(15_604), Some(7_000), Some(112), Some(16)),
        (None, None, Some(7_000), Some(112), Some(16)),
        (None, Some(0), Some(7_000), Some(112), Some(16)),
        (Some(10_196), Some(11_186), Some(3_000), Some(46), Some(15)),
        (None, Some(15_604), None, Some(112), None),
        (None, Some(15_604), Some(7_000), Some(0), None),
        (None, Some(15_604), Some(7_000), None, None),
    ] {
        sqlx::query(
            "update model_requests
             set output_tokens = $1,
           reasoning_output_tokens = case when $1 > 0 then 20 else null end,
           request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'timings', coalesce(request_observation_json #> '{timings}', '{}'::jsonb) || jsonb_build_object(
             'local', coalesce(request_observation_json #> '{timings,local}', '{}'::jsonb) || jsonb_build_object(
               'firstTokenMs', $2::bigint,
               'latencyMs', $3::bigint),
             'upstream', coalesce(request_observation_json #> '{timings,upstream}', '{}'::jsonb) || jsonb_build_object(
               'responseMs', $4::bigint, 'engineMs', 2.450638))))
             where id = 'req_observe_success'",
        )
        .bind(output)
        .bind(first_token)
        .bind(latency)
        .bind(upstream)
        .execute(&database.pool)
        .await
        .unwrap();

        super::drain_analytics(&database.pool).await;
        let records = repository
            .list_usage_records(UsageRecordQuery {
                status: Default::default(),
                range,
                filter: UsageRecordFilter::default(),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .expect("official duration in usage list");
        let record = records
            .items
            .iter()
            .find(|record| record.id == "req_observe_success")
            .unwrap();
        assert_eq!(
            record.upstream_response_ms,
            upstream.map(|value| value as u64)
        );
        let detail = repository
            .usage_record_detail("req_observe_success")
            .await
            .expect("official duration in usage detail");
        assert_eq!(
            detail.request.upstream_response_ms,
            record.upstream_response_ms
        );

        let summary = repository
            .usage_insights_observation(
                range,
                UsageRecordFilter::default(),
                gateway_admin::model::observability::Granularity::Hour,
                true,
            )
            .await
            .map(|snapshot| snapshot.overview)
            .expect("throughput summary");
        assert_percentile(
            summary.requests.output_throughput_p10.map(|v| v as f64),
            expected.map(|v| v as f64),
        );
        assert_percentile(
            summary.requests.output_throughput_p50.map(|v| v as f64),
            expected.map(|v| v as f64),
        );
        assert_percentile(
            summary.requests.output_throughput_p90.map(|v| v as f64),
            expected.map(|v| v as f64),
        );

        let usage = store
            .usage_trend(
                admin_range,
                admin_observability::UsageFilter::default(),
                admin_observability::Granularity::FifteenMinutes,
            )
            .await
            .expect("usage throughput trend");
        let dashboard = store
            .dashboard_trend(
                admin_range,
                admin_observability::Granularity::FifteenMinutes,
            )
            .await
            .expect("dashboard throughput trend");
        for trend in [usage, dashboard] {
            for value in [
                trend
                    .iter()
                    .find_map(|point| point.metrics.output_throughput_p10),
                trend
                    .iter()
                    .find_map(|point| point.metrics.output_throughput_p50),
                trend
                    .iter()
                    .find_map(|point| point.metrics.output_throughput_p90),
            ] {
                assert_percentile(value.map(|v| v as f64), expected.map(|v| v as f64));
            }
        }
    }

    database.close().await;
}

#[tokio::test]
async fn observability_preserves_and_filters_opaque_response_ids() {
    let Some(database) = TestDatabase::create("observability_opaque_response_id").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let response_id = format!("resp_{}\0opaque", "x".repeat(4_096));
    sqlx::query(
        "update model_requests
         set client_response_id = $1, upstream_response_id = $1
         where id = 'req_observe_success'",
    )
    .bind(response_id.as_bytes().to_vec())
    .execute(&database.pool)
    .await
    .expect("persist opaque response IDs");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);

    let records = repository
        .list_usage_records(UsageRecordQuery {
            status: Default::default(),
            range,
            filter: UsageRecordFilter {
                response_id: Some(response_id.clone()),
                ..UsageRecordFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("filter opaque response ID");
    assert_eq!(records.total, 1);
    assert_eq!(records.items[0].id, "req_observe_success");
    let detail = repository
        .usage_record_detail("req_observe_success")
        .await
        .expect("usage detail with opaque response IDs");
    assert_eq!(
        detail.request.client_response_id.as_deref(),
        Some(response_id.as_str())
    );
    assert_eq!(
        detail.request.upstream_response_id.as_deref(),
        Some(response_id.as_str())
    );

    database.close().await;
}

#[tokio::test]
async fn usage_page_and_totals_count_the_first_quarter_only_once_for_precise_ranges() {
    let Some(database) = TestDatabase::create("precise_usage_range").await else {
        return;
    };
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    seed_observability_facts(&database.pool, now).await.unwrap();
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let range = ObservabilityRange::new(
        now - TimeDelta::minutes(30) + TimeDelta::nanoseconds(123),
        now,
    )
    .unwrap();
    for current_page in [1, 2] {
        let page = repository
            .list_usage_records(UsageRecordQuery {
                status: admin_observability::UsageRecordStatus::All,
                range,
                filter: UsageRecordFilter::default(),
                current_page,
                page_size: ObservabilityPageSize::new(1).unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(page.total, 2);
        let expected = if current_page == 1 {
            "req_observe_failed"
        } else {
            "req_observe_success"
        };
        assert_eq!(page.items[0].id, expected);
    }
    let observation = admin_observability_store(&database.pool)
        .usage_insights_observation(
            admin_observability::TimeRange::new(range.start, range.end).unwrap(),
            Default::default(),
            admin_observability::Granularity::FifteenMinutes,
            false,
        )
        .await
        .unwrap();
    assert_eq!(observation.overview.requests.request_count, 3);
    assert_eq!(observation.overview.requests.total_tokens, 120);
    database.close().await;
}

#[tokio::test]
async fn usage_summary_keeps_sparse_history_and_dirty_quarters_disjoint() {
    let Some(database) = TestDatabase::create("usage_sparse_history").await else {
        return;
    };
    let start = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    for minute in [0, 15, 60, 75, 90, 180, 240, 255] {
        super::analytics::seed(
            &database.pool,
            &format!("sparse_{minute}"),
            start + TimeDelta::minutes(minute),
            &[],
        )
        .await;
    }
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let edges = ObservabilityRange::new(
        start + TimeDelta::minutes(15),
        start + TimeDelta::minutes(255),
    )
    .unwrap();
    let summary = repository
        .usage_summary(edges, Default::default())
        .await
        .unwrap();
    assert_eq!(summary.requests.request_count, 6);
    sqlx::query("update request_analytics_facts set total_tokens=500 where id='sparse_75'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("insert into request_analytics_pending_buckets(bucket_start,oldest_pending_at) values($1,now()),($2,now())")
        .bind(start + TimeDelta::minutes(75))
        .bind(start + TimeDelta::minutes(195))
        .execute(&database.pool)
        .await
        .unwrap();
    let history = ObservabilityRange::new(
        start - TimeDelta::days(1_000_000),
        start + TimeDelta::days(1_000_000),
    )
    .unwrap();
    let summary = repository
        .usage_summary(history, Default::default())
        .await
        .unwrap();
    assert_eq!(summary.requests.request_count, 8);
    assert_eq!(summary.requests.total_tokens, 7 * 120 + 500);
    database.close().await;
}

#[tokio::test]
async fn recent_account_usage_limits_tied_successes_by_name_then_id() {
    use gateway_store::postgres::{PgProviderAccountRepository, ProviderAccountRepository};

    let Some(database) = TestDatabase::create("recent_account_usage").await else {
        return;
    };
    let start = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let range = ObservabilityRange::new(start, start + TimeDelta::hours(1)).unwrap();
    let accounts = PgProviderAccountRepository::new(database.pool.clone());
    for (id, name, request) in [
        ("acct_idle", "idle", None),
        ("acct_before", "before", Some((-1, "succeeded"))),
        ("acct_end", "end", Some((60, "succeeded"))),
        ("acct_failed", "failed", Some((59, "failed"))),
        ("acct_a", "beta", Some((0, "succeeded"))),
        ("acct_c", "alpha", Some((0, "succeeded"))),
        ("acct_b", "alpha", Some((0, "succeeded"))),
        ("acct_latest", "zulu", Some((30, "succeeded"))),
    ] {
        let mut account = super::provider_accounts::account(id, id);
        account.name = name.to_owned();
        accounts.insert_provider_account(account).await.unwrap();
        let Some((minute, outcome)) = request else {
            continue;
        };
        super::analytics::seed(&database.pool, id, start + TimeDelta::minutes(minute), &[]).await;
        sqlx::query(
            "update model_requests set provider_kind='openai',provider_account_ref=$1,outcome=$2 where id=$1",
        )
        .bind(id)
        .bind(outcome)
        .execute(&database.pool)
        .await
        .unwrap();
    }
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let ranked = ["acct_latest", "acct_b", "acct_c", "acct_a"];
    // 在同名账号之间截断，另用足够大的上限检查无有效请求的账号不会补位
    for (limit, expected) in [(2, &ranked[..2]), (8, &ranked[..])] {
        let recent = repository
            .provider_account_usage(ProviderAccountUsageQuery::recent(range, limit).unwrap())
            .await
            .unwrap();
        assert_eq!(
            recent
                .iter()
                .map(|account| account.account_id.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }
    database.close().await;
}

#[tokio::test]
async fn account_usage_merges_imported_and_native_tokens_for_precise_ranges() {
    let Some(database) = TestDatabase::create("precise_usage_contribution").await else {
        return;
    };
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    seed_observability_facts(&database.pool, now).await.unwrap();
    super::drain_analytics(&database.pool).await;
    sqlx::query(
        "insert into request_analytics_1h
         (bucket_start,collection,dimensions,outcome,schema_version,histogram_version,counts,costs,distributions)
         values ($1, 'usage_contribution', array['openai','upstream-model','acct_observe','','','','import'],
                 '',0,0,'{\"total_tokens\":80}','{}','{}')",
    )
    .bind(now - TimeDelta::hours(1))
    .execute(&database.pool)
    .await
    .unwrap();
    let repository = observability_repository(&database.pool);
    for nanos in [0, 123] {
        let start = now - TimeDelta::minutes(70) + TimeDelta::nanoseconds(nanos);
        let range = ObservabilityRange::new(start, now).unwrap();
        let accounts = repository
            .provider_account_usage(
                ProviderAccountUsageQuery::for_accounts(range, vec!["acct_observe".to_owned()])
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accounts[0].total_tokens, Some(200), "start {start}");
        assert_eq!(accounts[0].models[0].total_tokens, Some(200));
    }
    database.close().await;
}

#[tokio::test]
async fn account_window_falls_back_to_components_per_import() {
    use gateway_admin::{model::accounts::AccountUsageWindowQuery, ports::store::AccountStore};
    let Some(database) = TestDatabase::create("usage_import_tokens").await else {
        return;
    };
    let start = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    sqlx::query(
        r#"insert into request_analytics_1h
         (bucket_start,collection,dimensions,outcome,schema_version,histogram_version,counts,costs,distributions)
         values ($1, 'usage_contribution', array['openai','model','account','','','','total'],
                 '',0,0,'{"total_tokens":80,"input_tokens":10}','{}','{}'),
                ($1, 'usage_contribution', array['openai','model','account','','','','parts'],
                 '',0,0,'{"input_tokens":15,"output_tokens":5}','{}','{}')"#,
    )
    .bind(start)
    .execute(&database.pool)
    .await
    .unwrap();
    let windows = super::admin_account_store(&database.pool)
        .load_account_usage_by_windows(&[AccountUsageWindowQuery {
            models: None,
            account_id: "account".into(),
            key: "window".into(),
            range: admin_observability::TimeRange::new(start, start + TimeDelta::hours(1)).unwrap(),
        }])
        .await
        .unwrap();
    assert_eq!(windows[0].usage.total_tokens, Some(100));
    assert_eq!(windows[0].usage.models[0].total_tokens, Some(100));
    database.close().await;
}

#[tokio::test]
async fn usage_page_should_always_return_total() {
    let Some(database) = TestDatabase::create("usage_page_with_total").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    super::drain_analytics(&database.pool).await;
    let page = observability_repository(&database.pool)
        .list_usage_records(UsageRecordQuery {
            status: Default::default(),
            range,
            filter: UsageRecordFilter::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("usage page with total");

    assert_eq!(page.total, 1);
    assert_eq!(page.current_page, 1);
    assert_eq!(page.page_size, 10);
    assert_eq!(page.items[0].client_api_key_name, None);
    database.close().await;
}

#[tokio::test]
async fn usage_list_and_diagnostics_preserve_account_snapshots_by_id() {
    let Some(database) = TestDatabase::create("usage_account_notes").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, email, notes, upstream_user_id,
           upstream_account_id, plan_type, authentication_kind,
           provider_credentials_json, credential_revision, credential_observed_at,
           has_refresh_token, created_at, updated_at
         ) select 'acct_team', provider_kind, name, email, '团队工作区', upstream_user_id,
                  'team-workspace', 'team', authentication_kind,
                  provider_credentials_json, credential_revision, credential_observed_at,
                  has_refresh_token, created_at, updated_at
           from provider_accounts where id = 'acct_observe'",
    )
    .execute(&database.pool)
    .await
    .expect("seed same-email team account");
    sqlx::query(
        "update model_requests
         set provider_account_ref = 'acct_team',
             request_observation_json = jsonb_set(request_observation_json, '{account}', (request_observation_json->'account') || '{\"planTypeSnapshot\":\"team\",\"notesSnapshot\":\"团队工作区\"}'::jsonb),
             downstream_committed_at = completed_at
         where id = 'req_observe_uncommitted'",
    )
    .execute(&database.pool)
    .await
    .expect("assign completed request to team account");
    let range =
        admin_observability::TimeRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
            .expect("admin observability range");
    super::drain_analytics(&database.pool).await;
    let store = admin_observability_store(&database.pool);

    for (notes, plan) in [
        (None, Some("pro")),
        (Some("个人主号"), Some("plus")),
        (Some("个人备用号"), Some("pro")),
        (None, None),
    ] {
        sqlx::query(
            "update provider_accounts set notes = $1, plan_type = $2 where id = 'acct_observe'",
        )
        .bind(notes)
        .bind(plan)
        .execute(&database.pool)
        .await
        .expect("update current account notes");
        super::drain_analytics(&database.pool).await;
        let page = store
            .list_usage_records(admin_observability::UsageQuery {
                status: Default::default(),
                range,
                filter: admin_observability::UsageFilter::default(),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).expect("page size"),
            })
            .await
            .expect("usage list with current notes");
        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 2);
        let personal = page
            .items
            .iter()
            .find(|record| record.id == "req_observe_success")
            .expect("personal request");
        let team = page
            .items
            .iter()
            .find(|record| record.id == "req_observe_uncommitted")
            .expect("team request");
        assert_eq!(
            personal.provider_account_ref.as_deref(),
            Some("acct_observe")
        );
        assert_eq!(personal.provider_account_email, team.provider_account_email);
        assert_eq!(personal.provider_account_notes.as_deref(), None);
        assert_eq!(personal.provider_account_plan_type.as_deref(), Some("pro"));
        assert_eq!(team.provider_account_plan_type.as_deref(), Some("team"));
        let diagnostics = store
            .usage_diagnostics(
                range,
                admin_observability::UsageFilter::default(),
                admin_observability::DiagnosticDimension::Account,
                100,
            )
            .await
            .expect("account plans");
        assert_eq!(
            diagnostics
                .items
                .iter()
                .find(|item| item.key == "acct_observe")
                .expect("personal diagnostics")
                .account_plan_type
                .as_deref(),
            Some("pro")
        );
        assert_eq!(
            diagnostics
                .items
                .iter()
                .find(|item| item.key == "acct_team")
                .expect("team diagnostics")
                .account_plan_type
                .as_deref(),
            Some("team")
        );
        assert_eq!(team.provider_account_notes.as_deref(), Some("团队工作区"));
    }

    let dashboard = store
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("dashboard with current account notes");
    assert_eq!(
        dashboard
            .recent_requests
            .iter()
            .find(|record| record.provider_account_ref.as_deref() == Some("acct_team"))
            .expect("team dashboard request")
            .provider_account_notes
            .as_deref(),
        Some("团队工作区")
    );

    sqlx::query("delete from provider_accounts where id = 'acct_team'")
        .execute(&database.pool)
        .await
        .expect("delete team account");
    super::drain_analytics(&database.pool).await;
    let page = store
        .list_usage_records(admin_observability::UsageQuery {
            status: Default::default(),
            range,
            filter: admin_observability::UsageFilter {
                provider_account_ref: Some("acct_team".to_owned()),
                ..admin_observability::UsageFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("deleted account history");
    assert_eq!(page.total, 1);
    assert_eq!(
        page.items[0].provider_account_ref.as_deref(),
        Some("acct_team")
    );
    assert_eq!(
        page.items[0].provider_account_email.as_deref(),
        Some("account@example.invalid")
    );
    assert_eq!(
        page.items[0].provider_account_notes.as_deref(),
        Some("团队工作区")
    );
    assert_eq!(
        page.items[0].provider_account_plan_type.as_deref(),
        Some("team")
    );
    let diagnostics = store
        .usage_diagnostics(
            range,
            admin_observability::UsageFilter {
                provider_account_ref: Some("acct_team".to_owned()),
                ..Default::default()
            },
            admin_observability::DiagnosticDimension::Account,
            100,
        )
        .await
        .expect("deleted account diagnostics");
    assert_eq!(
        diagnostics.items[0].account_plan_type.as_deref(),
        Some("team")
    );
    for (authentication_kind, plan_type) in [
        (Some("api_key"), None),
        (Some("oauth"), Some("team")),
        (None, None),
    ] {
        sqlx::query(
            "update model_requests set request_observation_json = jsonb_set(
                request_observation_json, '{account}',
                (request_observation_json->'account') || jsonb_build_object(
                    'authenticationKind', $1::text, 'planTypeSnapshot', $2::text
                )
             ) where id = 'req_observe_uncommitted'",
        )
        .bind(authentication_kind)
        .bind(plan_type)
        .execute(&database.pool)
        .await
        .expect("update request authentication snapshot");
        super::drain_analytics(&database.pool).await;
        let diagnostics = store
            .usage_diagnostics(
                range,
                admin_observability::UsageFilter {
                    provider_account_ref: Some("acct_team".to_owned()),
                    ..Default::default()
                },
                admin_observability::DiagnosticDimension::Account,
                100,
            )
            .await
            .expect("deleted account authentication snapshot");
        assert_eq!(diagnostics.items.len(), 1);
        assert_eq!(
            diagnostics.items[0].account_authentication_kind.as_deref(),
            authentication_kind
        );
        assert_eq!(diagnostics.items[0].account_plan_type.as_deref(), plan_type);
    }
    database.close().await;
}

#[tokio::test]
async fn usage_search_should_ignore_request_ids_and_preserve_exact_filters() {
    let Some(database) = TestDatabase::create("usage_search_without_request_ids").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    for search in [
        "req_observe",
        "req_observe_success",
        "upstream_req",
        "upstream_req_success",
    ] {
        assert_usage_search_ids(&database.pool, range, search, &[]).await;
    }
    for filter in [
        UsageRecordFilter {
            request_id: Some("req_observe_success".to_owned()),
            ..Default::default()
        },
        UsageRecordFilter {
            upstream_request_id: Some("upstream_req_success".to_owned()),
            ..Default::default()
        },
    ] {
        let page = observability_repository(&database.pool)
            .list_usage_records(UsageRecordQuery {
                status: Default::default(),
                range,
                filter,
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).expect("page size"),
            })
            .await
            .expect("exact request identity filter");
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, "req_observe_success");
    }
    database.close().await;
}

#[tokio::test]
async fn usage_account_filter_matches_only_historical_names_and_emails() {
    use admin_observability::UsageRecordStatus::{All, Error, Success};

    let Some(database) = TestDatabase::create("usage_account_filter").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    seed_calculated_billing_facts(&database.pool, now)
        .await
        .expect("seed unrelated request");
    sqlx::query(
        "update model_requests set request_observation_json = jsonb_set(
           request_observation_json, '{account}', case when id = 'req_observe_success'
             then jsonb_build_object('email', $1::text)
             else jsonb_build_object('name', $2::text) end)
         where id in ('req_observe_success', 'req_observe_failed')",
    )
    .bind(r"alice_%\ops@example.invalid")
    .bind("alice team")
    .execute(&database.pool)
    .await
    .expect("set email-only and name-only snapshots");
    super::drain_analytics(&database.pool).await;

    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now).expect("range");
    let repo = observability_repository(&database.pool);
    for (status, search, page, total, expected_id) in [
        (Success, r"_%\", 1, 1, Some("req_observe_success")),
        (Error(None), "team", 1, 1, Some("req_observe_failed")),
        (All, "alice", 1, 2, Some("req_observe_failed")),
        (All, "alice", 2, 2, Some("req_observe_success")),
        (Error(None), "@example", 1, 0, None),
        (All, "ALICE", 1, 0, None),
        (All, "alice%ops", 1, 0, None),
        (All, "public-model", 1, 0, None),
    ] {
        let result = repo
            .list_usage_records(UsageRecordQuery {
                status,
                range,
                filter: UsageRecordFilter {
                    provider_account_search: Some(search.to_owned()),
                    ..Default::default()
                },
                current_page: page,
                page_size: ObservabilityPageSize::new(1).expect("page size"),
            })
            .await
            .expect("filter usage by account snapshot");
        assert_eq!(result.total, total, "{status:?} {search} page {page}");
        assert_eq!(
            result.items.first().map(|item| item.id.as_str()),
            expected_id,
            "{status:?} {search} page {page}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn usage_search_should_match_account_email_and_name_substrings() {
    let Some(database) = TestDatabase::create("usage_account_contains").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    for search in [
        "account@example.invalid",
        "account@",
        "primary",
        "pri",
        "count@example.invalid",
        "example.invalid",
        "rimary",
    ] {
        assert_usage_search_ids(&database.pool, range, search, &["req_observe_success"]).await;
    }
    for search in ["missing@example.invalid", "EXAMPLE.INVALID", "PRIMARY"] {
        assert_usage_search_ids(&database.pool, range, search, &[]).await;
    }

    sqlx::query("update model_requests set request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'account', coalesce(request_observation_json #> '{account}', '{}'::jsonb) || jsonb_build_object(
             'email', null)))")
        .execute(&database.pool)
        .await
        .expect("clear account email snapshots");
    assert_usage_search_ids(&database.pool, range, "primary", &["req_observe_success"]).await;
    assert_usage_search_ids(&database.pool, range, "account@", &[]).await;

    sqlx::query("update model_requests set request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'account', coalesce(request_observation_json #> '{account}', '{}'::jsonb) || jsonb_build_object(
             'name', null)))")
        .execute(&database.pool)
        .await
        .expect("clear account name snapshots");
    assert_usage_search_ids(
        &database.pool,
        range,
        "acct_observe",
        &["req_observe_success"],
    )
    .await;
    database.close().await;
}

#[tokio::test]
async fn usage_search_should_preserve_account_snapshots_after_account_changes() {
    let Some(database) = TestDatabase::create("usage_account_history").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    // 搜索与列表都使用请求发生时的快照，不能随当前账号资料变化或删除而改变
    for mutation in [
        "update provider_accounts set name = 'renamed', email = 'renamed@example.invalid'
         where id = 'acct_observe'",
        "delete from provider_accounts where id = 'acct_observe'",
    ] {
        sqlx::query(mutation)
            .execute(&database.pool)
            .await
            .expect("change current account");
        for search in ["account@example.invalid", "primary"] {
            assert_usage_search_ids(&database.pool, range, search, &["req_observe_success"]).await;
        }
        for search in ["renamed@example.invalid", "renamed"] {
            assert_usage_search_ids(&database.pool, range, search, &[]).await;
        }
    }
    database.close().await;
}

#[tokio::test]
async fn usage_search_should_treat_account_snapshot_wildcards_as_literals() {
    let Some(database) = TestDatabase::create("usage_account_literals").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query(
        "update model_requests
         set request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'account', coalesce(request_observation_json #> '{account}', '{}'::jsonb) || jsonb_build_object(
             'email', $1::text,
             'name', $2::text)))",
    )
    .bind("account_team%tag@example.invalid")
    .bind(r"primary\ops_100%")
    .execute(&database.pool)
    .await
    .expect("set account snapshots with literal wildcard characters");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    for search in [
        "account_team%tag@example.invalid",
        "account_",
        "account_team%",
        "team%tag",
        "_team%",
        r"primary\",
        r"primary\ops_",
        r"primary\ops_100%",
        r"\ops_",
        "100%",
    ] {
        assert_usage_search_ids(&database.pool, range, search, &["req_observe_success"]).await;
    }
    for search in ["account%", "account_team_", "primary_", r"primary\ops%"] {
        assert_usage_search_ids(&database.pool, range, search, &[]).await;
    }
    database.close().await;
}

async fn assert_usage_search_ids(
    pool: &PgPool,
    range: ObservabilityRange,
    search: &str,
    expected_ids: &[&str],
) {
    let page = observability_repository(pool)
        .list_usage_records(UsageRecordQuery {
            status: Default::default(),
            range,
            filter: UsageRecordFilter {
                search: Some(search.to_owned()),
                ..UsageRecordFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("search usage by account snapshot");

    assert_eq!(
        page.total,
        u64::try_from(expected_ids.len()).expect("expected total"),
        "search: {search}"
    );
    assert_eq!(
        page.items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        expected_ids,
        "search: {search}"
    );
}

#[tokio::test]
async fn usage_and_error_search_match_key_names_instead_of_credentials() {
    let Some(database) = TestDatabase::create("usage_client_api_key_search").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query("update model_requests set request_observation_json = jsonb_set(request_observation_json, '{request}', (request_observation_json->'request') || jsonb_build_object('clientApiKeyNameSnapshot', 'Production_%专用'))")
        .execute(&database.pool).await.unwrap();
    let plaintext_key = format!("sk_{}", "K".repeat(43));
    sqlx::query(
        "insert into client_api_keys (id, name, key, enabled, created_at, updated_at)
         values ('key_observe', 'Production_%专用', $1, true, $2, $2)",
    )
    .bind(&plaintext_key)
    .bind(now)
    .execute(&database.pool)
    .await
    .expect("seed searchable client API key");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    for key in [plaintext_key.as_str(), "custom-key+/123"] {
        sqlx::query("update client_api_keys set key = $1 where id = 'key_observe'")
            .bind(key)
            .execute(&database.pool)
            .await
            .unwrap();
        for (search, expected) in [
            ("production", 1),
            ("PRODUCTION_%", 1),
            ("DUCTION", 1),
            ("_%专", 1),
            ("专用", 1),
            ("ProductionX", 0),
            (key, 0),
            (&key[..10], 0),
        ] {
            super::drain_analytics(&database.pool).await;
            let page = repository
                .list_usage_records(UsageRecordQuery {
                    status: Default::default(),
                    range,
                    filter: UsageRecordFilter {
                        search: Some(search.to_owned()),
                        ..UsageRecordFilter::default()
                    },
                    current_page: 1,
                    page_size: ObservabilityPageSize::new(10).expect("page size"),
                })
                .await
                .expect("search usage by client API key name");

            assert_eq!(page.total, expected, "search: {search}");
            assert_eq!(page.items.len() as u64, expected);
            if expected == 1 {
                assert_eq!(page.items[0].id, "req_observe_success");
                assert_eq!(
                    page.items[0].client_api_key_name.as_deref(),
                    Some("Production_%专用")
                );
            }
            let errors = repository
                .list_ops_errors(OpsErrorQuery {
                    range,
                    filter: OpsErrorFilter {
                        search: Some(search.to_owned()),
                        ..Default::default()
                    },
                    current_page: 1,
                    page_size: ObservabilityPageSize::new(10).unwrap(),
                })
                .await
                .unwrap();
            assert_eq!(errors.total, expected * 2, "error search: {search}");
            assert_eq!(errors.items.len() as u64, expected * 2);
            for error in &errors.items {
                assert_eq!(
                    error.client_api_key_name.as_deref(),
                    Some("Production_%专用")
                );
            }
        }
    }
    for name in [Some("Renamed Key"), None] {
        if let Some(name) = name {
            sqlx::query("update client_api_keys set name = $1 where id = 'key_observe'")
                .bind(name)
                .execute(&database.pool)
                .await
                .unwrap();
        } else {
            sqlx::query("delete from client_api_keys where id = 'key_observe'")
                .execute(&database.pool)
                .await
                .unwrap();
        }
        super::drain_analytics(&database.pool).await;
        let page = repository
            .list_usage_records(UsageRecordQuery {
                status: Default::default(),
                range,
                filter: UsageRecordFilter::default(),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(
            page.items[0].client_api_key_name.as_deref(),
            Some("Production_%专用")
        );
        let errors = repository
            .list_ops_errors(OpsErrorQuery {
                range,
                filter: OpsErrorFilter::default(),
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(errors.total, 2);
        assert!(
            errors
                .items
                .iter()
                .all(|error| error.client_api_key_name.as_deref() == Some("Production_%专用"))
        );
    }
    database.close().await;
}

#[tokio::test]
async fn ops_search_should_match_literal_substrings_from_both_sources() {
    let Some(database) = TestDatabase::create("ops_literal_contains_search").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");

    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    for (search, expected) in [
        ("observe_failed", 2),
        ("_limit", 2),
        ("observe_retry", 1),
        ("OBSERVE", 0),
        ("req%", 0),
        ("rate%limit", 0),
        ("rate__limit", 0),
        (r"\", 0),
    ] {
        for current_page in 1..=3 {
            let page = repository
                .list_ops_errors(OpsErrorQuery {
                    range,
                    filter: OpsErrorFilter {
                        search: Some(search.to_owned()),
                        ..OpsErrorFilter::default()
                    },
                    current_page,
                    page_size: ObservabilityPageSize::new(1).expect("page size"),
                })
                .await
                .expect("ops literal substring search");
            assert_eq!(page.total, expected, "search: {search}");
            assert_eq!(
                page.items.len(),
                usize::from(u64::from(current_page) <= expected),
                "search: {search}, page: {current_page}"
            );
        }
    }
    database.close().await;
}

#[tokio::test]
async fn ops_errors_preserve_each_event_accounts_subscription_snapshot() {
    let Some(database) = TestDatabase::create("ops_account_subscription").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, email, upstream_user_id, upstream_account_id,
           plan_type, authentication_kind, provider_credentials_json,
           credential_revision, credential_observed_at, has_refresh_token,
           created_at, updated_at
         ) select 'acct_retry', provider_kind, name, email, upstream_user_id,
                  'retry-workspace', 'team', authentication_kind,
                  provider_credentials_json, credential_revision, credential_observed_at,
                  has_refresh_token, created_at, updated_at
           from provider_accounts where id = 'acct_observe'",
    )
    .execute(&database.pool)
    .await
    .expect("seed same-email retry account");
    sqlx::query(
        "update ops_events set
                               provider_account_ref = 'acct_retry', provider_account_plan_type_snapshot = 'team'
         where id = 'ops_observe_retry'",
    )
    .execute(&database.pool)
    .await
    .expect("assign retry event to its own account");
    let query = admin_observability::OpsErrorQuery {
        range: admin_observability::TimeRange::new(
            now - TimeDelta::hours(1),
            now + TimeDelta::hours(1),
        )
        .expect("ops range"),
        filter: admin_observability::OpsErrorFilter::default(),
        current_page: 1,
        page_size: ObservabilityPageSize::new(10).expect("page size"),
    };
    super::drain_analytics(&database.pool).await;
    let store = admin_observability_store(&database.pool);
    for plan in [Some("pro"), Some("plus"), None] {
        sqlx::query("update provider_accounts set plan_type = $1 where id = 'acct_observe'")
            .bind(plan)
            .execute(&database.pool)
            .await
            .expect("update current subscription");
        super::drain_analytics(&database.pool).await;
        let page = store
            .list_ops_errors(query.clone())
            .await
            .expect("ops page");
        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 2);
        let request = page
            .items
            .iter()
            .find(|error| error.source == "model_request")
            .expect("request error");
        let event = page
            .items
            .iter()
            .find(|error| error.source == "ops_event")
            .expect("retry event");
        assert_eq!(request.provider_account_email, event.provider_account_email);
        assert_eq!(request.provider_account_plan_type.as_deref(), Some("pro"));
        assert_eq!(event.provider_account_plan_type.as_deref(), Some("team"));
    }
    sqlx::query(
        "update ops_events set model_request_id = null, attempt_index = null
         where id = 'ops_observe_retry'",
    )
    .execute(&database.pool)
    .await
    .expect("detach event from request");
    super::drain_analytics(&database.pool).await;
    let page = store
        .list_ops_errors(query.clone())
        .await
        .expect("ops page");
    assert_eq!(
        page.items
            .iter()
            .find(|error| error.source == "ops_event")
            .expect("standalone event")
            .provider_account_plan_type
            .as_deref(),
        Some("team")
    );
    sqlx::query("delete from provider_accounts where id = 'acct_retry'")
        .execute(&database.pool)
        .await
        .expect("delete retry account");
    super::drain_analytics(&database.pool).await;
    let page = store
        .list_ops_errors(query)
        .await
        .expect("deleted account history");
    assert_eq!(page.total, 2);
    let event = page
        .items
        .iter()
        .find(|error| error.source == "ops_event")
        .expect("deleted account event");
    assert_eq!(event.provider_account_ref.as_deref(), Some("acct_retry"));
    assert_eq!(event.provider_account_plan_type.as_deref(), Some("team"));
    database.close().await;
}

#[tokio::test]
async fn ops_should_include_incomplete_upstream_errors() {
    let Some(database) = TestDatabase::create("ops_incomplete_error").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    let raw_error = r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"Invalid `previous_response_id`."}}"#;
    sqlx::query(
        "update model_requests
            set outcome = 'incomplete',
           error_kind = 'invalid_request',
           client_transport = 'websocket',
           upstream_transport = 'websocket',
           downstream_committed_at = completed_at,
           client_status_code = null,
           upstream_status_code = 400,
           error_details = $1,
           request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'error', coalesce(request_observation_json #> '{error}', '{}'::jsonb) || jsonb_build_object(
             'providerErrorCode', null)))
          where id = 'req_observe_failed'",
    )
    .bind(raw_error)
    .execute(&database.pool)
    .await
    .unwrap();
    super::drain_analytics(&database.pool).await;
    let page = admin_observability_store(&database.pool)
        .list_ops_errors(admin_observability::OpsErrorQuery {
            range: admin_observability::TimeRange::new(
                now - TimeDelta::hours(1),
                now + TimeDelta::hours(1),
            )
            .unwrap(),
            filter: admin_observability::OpsErrorFilter {
                request_id: Some("req_observe_failed".to_owned()),
                status_code: Some(400),
                ..admin_observability::OpsErrorFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).unwrap(),
        })
        .await
        .expect("incomplete request must be available in admin error troubleshooting");
    database.close().await;

    assert_eq!(page.total, 1);
    assert_eq!(page.items.len(), 1);
    let error = &page.items[0];
    assert_eq!(error.source, "model_request");
    assert_eq!(error.failure_kind, "invalid_request");
    assert_eq!(error.upstream_status_code, Some(400));
    assert_eq!(error.client_status_code, None);
    assert_eq!(error.error_details.as_deref(), Some(raw_error));
}

#[tokio::test]
async fn ops_should_select_errors_independently_of_request_outcome() {
    let Some(database) = TestDatabase::create("ops_error_outcomes").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    let range =
        ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1)).unwrap();
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let mut results = Vec::new();
    for (outcome, error_kind, expected_count) in [
        ("incomplete", Some("upstream_unavailable"), 1),
        ("succeeded", Some("upstream_unavailable"), 1),
        ("failed", Some("upstream_unavailable"), 1),
        ("failed", None, 0),
        ("incomplete", None, 0),
        ("cancelled", Some("cancelled"), 0),
        ("incomplete", Some("cancelled"), 0),
        ("failed", Some("cancelled"), 0),
        ("succeeded", None, 0),
    ] {
        sqlx::query(
            "update model_requests set outcome = $1, error_kind = $2
              where id = 'req_observe_success'",
        )
        .bind(outcome)
        .bind(error_kind)
        .execute(&database.pool)
        .await
        .unwrap();
        super::drain_analytics(&database.pool).await;
        let page = repository
            .list_ops_errors(OpsErrorQuery {
                range,
                filter: OpsErrorFilter {
                    request_id: Some("req_observe_success".to_owned()),
                    ..OpsErrorFilter::default()
                },
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .unwrap();
        results.push((outcome, error_kind, expected_count, page));
    }
    database.close().await;

    for (outcome, error_kind, expected_count, page) in results {
        assert_eq!(
            page.total, expected_count,
            "total for outcome={outcome}, error_kind={error_kind:?}"
        );
        assert_eq!(
            page.items.len() as u64,
            expected_count,
            "items for outcome={outcome}, error_kind={error_kind:?}"
        );
        if let Some(error) = page.items.first() {
            assert_eq!(Some(error.failure_kind.as_str()), error_kind);
        }
    }
}

#[tokio::test]
async fn recovered_continuation_failure_should_be_visible_in_ops_but_hidden_from_business_metrics()
{
    let Some(database) = TestDatabase::create("observability_recovered_continuation").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query(
        "update model_requests
            set error_kind = 'continuation_recovery_required',
           continuation_affinity_hash = $2,
           continuation_requested = true,
           recovery_request_id = 'req_observe_success',
           recovered_at = $1,
           recovery_attempt_count = 1,
           request_observation_json = jsonb_strip_nulls(request_observation_json || jsonb_build_object(
           'continuation', coalesce(request_observation_json #> '{continuation}', '{}'::jsonb) || jsonb_build_object(
             'previousResponseIdHash', $3::text,
             'unavailableReason', 'reused_connection_lost'),
           'recovery', coalesce(request_observation_json #> '{recovery}', '{}'::jsonb) || jsonb_build_object(
             'retryDelayMs', 4000,
             'totalLatencyMs', 8000)))
          where id = 'req_observe_failed'",
    )
    .bind(now)
    .bind("a".repeat(64))
    .bind("b".repeat(64))
    .execute(&database.pool)
    .await
    .expect("mark continuation failure recovered");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);

    let overview = repository
        .usage_insights_observation(
            range,
            UsageRecordFilter::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .expect("usage summary without recovered intermediates");
    assert_eq!(overview.requests.request_count, 2);
    assert_eq!(overview.requests.failure_count, 0);
    assert_eq!(overview.attempts.attempt_count, 2);
    assert_eq!(overview.attempts.failure_count, 0);
    assert_eq!(overview.providers[0].request_count, 2);
    assert_eq!(overview.providers[0].failure_count, 0);

    let diagnostics = repository
        .usage_diagnostics(
            range,
            UsageRecordFilter::default(),
            DiagnosticDimension::Account,
            100,
        )
        .await
        .expect("diagnostics without recovered intermediates")
        .items;
    assert_eq!(diagnostics[0].request_count, 2);
    assert_eq!(diagnostics[0].failure_count, 0);

    let errors = repository
        .list_ops_errors(OpsErrorQuery {
            range,
            filter: OpsErrorFilter::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("ops errors retain recovered failures");
    assert_eq!(errors.total, 2);
    assert!(errors.items.iter().all(|error| {
        error.recovery_request_id.as_deref() == Some("req_observe_success")
            && error.recovered_at.is_some()
            && error.recovery_attempt_count == 1
    }));

    let retained: (String, Option<String>) = sqlx::query_as(
        "select outcome, recovery_request_id
           from model_requests where id = 'req_observe_failed'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load retained recovery audit row");
    assert_eq!(
        retained,
        ("failed".to_owned(), Some("req_observe_success".to_owned()))
    );
    // 同 Key 的跨平台恢复关系不能通过内置请求的详情、运维事件或诊断包带出
    sqlx::query("update model_requests set provider_origin='plugin',provider_kind='p-foreign' where id='req_observe_success'")
        .execute(&database.pool).await.unwrap();
    let builtin = repository
        .usage_record_detail("req_observe_failed")
        .await
        .unwrap();
    assert!(builtin.related_requests.is_empty());
    assert!(!builtin.request.recovered);
    let errors = repository
        .list_ops_errors(OpsErrorQuery {
            range,
            filter: OpsErrorFilter::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(errors.total, 2);
    assert!(
        errors
            .items
            .iter()
            .all(|item| item.recovery_request_id.is_none()
                && item.recovered_at.is_none()
                && item.recovery_attempt_count == 0
                && item.recovery_retry_delay_ms.is_none()
                && item.recovery_total_latency_ms.is_none())
    );
    let exported = admin_observability_store(&database.pool)
        .diagnostic_errors(
            &gateway_admin::model::diagnostics::DiagnosticTarget::Operation(
                "ops_observe_retry".into(),
            ),
            &ProviderScope::Builtin,
            1,
        )
        .await
        .unwrap();
    assert_eq!(exported.len(), 1);
    assert!(exported[0].recovery_request_id.is_none());
    let all = admin_observability_store(&database.pool)
        .usage_record_detail("req_observe_failed", &ProviderScope::All)
        .await
        .unwrap();
    assert_eq!(all.related_requests[0]["requestId"], "req_observe_success");
    assert!(all.request.recovered);
    database.close().await;
}

#[tokio::test]
async fn dashboard_account_metrics_should_partition_account_statuses() {
    let Some(database) = TestDatabase::create("dashboard_account_metrics").await else {
        return;
    };
    let now = Utc::now();
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, upstream_user_id, authentication_kind,
           provider_credentials_json, credential_revision, has_refresh_token,
           access_token_expires_at, enabled, credential_state,
           quota_access_state, quota_evidence, quota_access_observed_at,
           credential_observed_at, created_at, updated_at
         ) values
           ('acct_available', 'openai', 'available', 'user-available', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_expired', 'openai', 'expired', 'user-expired', 'oauth',
            '{}'::jsonb, 1, false, $1 - interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_rate_cooldown', 'openai', 'rate-cooldown', 'user-rate-cooldown', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_usage_limit', 'xai', 'usage-limit', 'user-usage-limit', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'exhausted', 'usage_limit_reached', $1,
            $1, $1, $1),
           ('acct_banned', 'xai', 'banned', 'user-banned', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'banned', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_disabled', 'xai', 'disabled', 'user-disabled', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', false, 'ready', 'allowed', null, $1,
            $1, $1, $1)",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .expect("seed account metric states");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("dashboard range");

    let metrics = repository
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("dashboard summary")
        .provider_accounts;

    assert_eq!(
        metrics,
        admin_observability::AccountPoolMetrics {
            total: 6,
            normal: 2,
            rate_limited: 0,
            quota_paused: 0,
            quota_exhausted: 1,
            disabled: 1,
            error: 2,
        }
    );
    database.close().await;
}

#[tokio::test]
async fn dashboard_account_metrics_with_cooldowns_should_only_reclassify_eligible_accounts() {
    let Some(database) = TestDatabase::create("dashboard_account_metrics_cooldowns").await else {
        return;
    };
    let now = Utc::now();
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, upstream_user_id, authentication_kind,
           provider_credentials_json, credential_revision, has_refresh_token,
           access_token_expires_at, enabled, credential_state,
           quota_access_state, quota_evidence, quota_access_observed_at,
           credential_observed_at, created_at, updated_at
         ) values
           ('acct_metrics_active', 'openai', 'active', 'user-active', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_metrics_active_cooling', 'openai', 'active-cooling', 'user-active-cooling', 'oauth',
            '{}'::jsonb, 2, false, $1 + interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_metrics_ready_quota', 'openai', 'ready-quota', 'user-ready-quota', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'exhausted', 'provider_denied', $1,
            $1, $1, $1),
           ('acct_metrics_cooling', 'openai', 'cooling', 'user-cooling', 'oauth',
            '{}'::jsonb, 3, false, $1 + interval '1 day', true, 'ready', 'exhausted', 'provider_denied', $1,
            $1, $1, $1),
           ('acct_metrics_stale_cooldown', 'openai', 'stale-cooldown', 'user-stale-cooldown', 'oauth',
            '{}'::jsonb, 4, false, $1 + interval '1 day', true, 'ready', 'allowed', null, $1,
            $1, $1, $1),
           ('acct_metrics_persistent_quota', 'openai', 'persistent-quota', 'user-persistent-quota', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', true, 'ready', 'exhausted', 'provider_denied', $1,
            $1, $1, $1),
           ('acct_metrics_expired', 'openai', 'expired', 'user-expired', 'oauth',
            '{}'::jsonb, 5, false, $1 - interval '1 second', true, 'ready', 'exhausted', 'provider_denied', $1,
            $1, $1, $1),
           ('acct_metrics_unknown', 'openai', 'unknown', 'user-unknown', 'oauth',
            '{}'::jsonb, 6, false, $1 + interval '1 day', true, 'unknown', 'unknown', null, null,
            $1, $1, $1),
           ('acct_metrics_disabled', 'openai', 'disabled', 'user-disabled', 'oauth',
            '{}'::jsonb, 1, false, $1 + interval '1 day', false, 'ready', 'allowed', null, $1,
            $1, $1, $1)",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .expect("seed cooldown account metric states");
    let snapshot = AccountRuntimeSnapshot {
        cooldown: [
            "acct_metrics_active_cooling",
            "acct_metrics_cooling",
            "acct_metrics_expired",
            "acct_metrics_unknown",
            "acct_metrics_stale_cooldown",
        ]
        .map(|id| {
            (
                id.to_owned(),
                (SystemTime::now() + Duration::from_secs(60)).into(),
            )
        })
        .into(),
        ..Default::default()
    };
    let repository = dashboard_repository_with_snapshot(&database.pool, snapshot);
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("dashboard range");

    super::drain_analytics(&database.pool).await;
    let metrics = repository
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("dashboard summary")
        .provider_accounts;

    assert_eq!(
        metrics,
        admin_observability::AccountPoolMetrics {
            total: 9,
            normal: 1,
            rate_limited: 2,
            quota_paused: 0,
            quota_exhausted: 3,
            disabled: 1,
            error: 2,
        }
    );
    database.close().await;
}

pub(super) fn dashboard_repository_with_snapshot(
    pool: &PgPool,
    snapshot: AccountRuntimeSnapshot,
) -> PgObservabilityRepository {
    PgObservabilityRepository::new(
        pool.clone(),
        Some(Arc::new(DashboardRuntime {
            snapshot,
            ..Default::default()
        })),
        observability_query_budget(),
    )
}

#[derive(Default)]
struct DashboardRuntime {
    reads: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    snapshot: AccountRuntimeSnapshot,
    redis: Option<gateway_store::redis::RedisAdminAccountRuntimeStore>,
}

#[async_trait::async_trait]
impl AccountRuntimeStore for DashboardRuntime {
    async fn account_concurrency(
        &self,
        _: &str,
        _: u64,
        _: u32,
    ) -> AdminStoreResult<AccountConcurrencyPage> {
        unreachable!()
    }

    async fn active_rate_limits(&self) -> AdminStoreResult<AccountRuntimeSnapshot> {
        unreachable!()
    }

    async fn account_runtime(&self, ids: &[String]) -> AdminStoreResult<AccountRuntimeSnapshot> {
        use std::sync::atomic::Ordering::Relaxed;
        self.reads.fetch_add(ids.len(), Relaxed);
        self.peak.fetch_max(ids.len(), Relaxed);
        if let Some(redis) = &self.redis {
            return redis.account_runtime(ids).await;
        }
        Ok(self.snapshot.clone())
    }

    async fn active_freezes(&self) -> AdminStoreResult<BTreeMap<String, AccountFreeze>> {
        unreachable!()
    }

    async fn finish_freeze(
        &self,
        _: &str,
        _: &AccountFreeze,
        _: Option<chrono::DateTime<Utc>>,
    ) -> AdminStoreResult<bool> {
        unreachable!()
    }
}

#[tokio::test]
async fn calculated_usage_billing_facts_keep_only_completed_calculated_costs() {
    let Some(database) = TestDatabase::create("calculated_usage_billing_facts").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    seed_calculated_billing_facts(&database.pool, now)
        .await
        .expect("seed calculated billing facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);

    let observation = repository
        .usage_insights_observation(
            range,
            UsageRecordFilter::default(),
            admin_observability::Granularity::FifteenMinutes,
            true,
        )
        .await
        .expect("projected costs");
    let costs = observation
        .costs
        .iter()
        .filter_map(|point| point.standard_amount.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(costs.len(), 1);
    assert_eq!(costs[0].as_str(), "1.25");
    let store = admin_observability_store(&database.pool);
    let observation = store
        .usage_insights_observation(
            admin_observability::TimeRange::new(range.start, range.end).unwrap(),
            admin_observability::UsageFilter::default(),
            admin_observability::Granularity::FifteenMinutes,
            true,
        )
        .await
        .expect("admin projected costs");
    assert_eq!(
        observation
            .costs
            .iter()
            .filter_map(|point| point.standard_amount.as_ref())
            .next()
            .unwrap()
            .as_str(),
        "1.25"
    );

    database.close().await;
}

#[tokio::test]
async fn admin_observability_adapter_preserves_utc_queries_metrics_costs_and_details() {
    let Some(database) = TestDatabase::create("admin_observability").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range =
        admin_observability::TimeRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
            .expect("admin observability range");
    super::drain_analytics(&database.pool).await;
    let store = admin_observability_store(&database.pool);

    let dashboard = store
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("admin dashboard summary");
    assert_eq!(dashboard.range, range);
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        3
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.first_token_latency_sum_ms)
            .sum::<u64>(),
        120
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.latency_sum_ms)
            .sum::<u64>(),
        900
    );
    assert_eq!(dashboard.provider_accounts.total, 1);
    assert_eq!(dashboard.account_usage[0].request_count, 1);
    assert_eq!(dashboard.account_usage[0].request_buckets.len(), 24);
    assert_eq!(
        dashboard.account_usage[0]
            .request_buckets
            .iter()
            .map(|bucket| bucket.request_count)
            .sum::<u64>(),
        1,
    );
    assert_eq!(dashboard.recent_requests.len(), 1);
    assert_eq!(
        dashboard.recent_requests[0].service_tier.as_deref(),
        Some("priority")
    );
    assert_eq!(dashboard.recent_requests[0].id, "req_observe_success");
    assert_eq!(
        dashboard.recent_requests[0]
            .cost_amount
            .as_ref()
            .expect("dashboard request cost")
            .as_str(),
        "1.25",
    );

    let dashboard_trend = store
        .dashboard_trend(range, admin_observability::Granularity::FifteenMinutes)
        .await
        .expect("admin dashboard trend");
    assert_eq!(
        dashboard_trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        3,
    );
    assert_eq!(
        dashboard_trend
            .iter()
            .map(|point| point.metrics.failure_count)
            .sum::<u64>(),
        1,
    );
    assert!(
        dashboard
            .trend
            .iter()
            .chain(&dashboard_trend)
            .all(|point| point.costs.is_empty()),
        "Dashboard 趋势不应触发未展示的成本聚合",
    );

    let trend = store
        .usage_trend(
            range,
            admin_observability::UsageFilter {
                outcome: Some(admin_observability::RequestOutcome::Succeeded),
                ..admin_observability::UsageFilter::default()
            },
            admin_observability::Granularity::FifteenMinutes,
        )
        .await
        .expect("admin usage trend");
    assert_eq!(
        trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        2,
    );
    assert_eq!(
        trend
            .iter()
            .flat_map(|point| &point.costs)
            .next()
            .expect("trend cost")
            .amount
            .as_str(),
        "1.25",
    );

    let first_page = store
        .list_usage_records(admin_observability::UsageQuery {
            status: Default::default(),
            range,
            filter: admin_observability::UsageFilter::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(1).expect("page size"),
        })
        .await
        .expect("first usage page");
    assert_eq!(first_page.total, 1);
    assert_eq!(first_page.items.len(), 1);
    assert_eq!(first_page.current_page, 1);
    assert_eq!(first_page.page_size, 1);
    assert_eq!(
        first_page.items[0].service_tier.as_deref(),
        Some("priority")
    );

    let deep_page = store
        .list_usage_records(admin_observability::UsageQuery {
            status: Default::default(),
            range,
            filter: admin_observability::UsageFilter::default(),
            current_page: 129,
            page_size: ObservabilityPageSize::new(1).expect("page size"),
        })
        .await
        .expect("direct deep usage page");
    assert_eq!(deep_page.current_page, 129);
    assert_eq!(deep_page.page_size, 1);
    assert_eq!(deep_page.total, 1);
    assert!(deep_page.items.is_empty());

    let filtered = store
        .list_usage_records(admin_observability::UsageQuery {
            status: Default::default(),
            range,
            filter: admin_observability::UsageFilter {
                scope: ProviderScope::Builtin,
                model_contains: None,
                client_api_key_name: None,
                provider_account_search: Some("@example.invalid".to_owned()),
                client_api_key_ref: Some("key_observe".to_owned()),
                request_id: Some("req_observe_success".to_owned()),
                provider_account_ref: Some("acct_observe".to_owned()),
                operation: Some("responses".to_owned()),
                provider_kind: Some("openai".to_owned()),
                model: Some("upstream-model".to_owned()),
                outcome: Some(admin_observability::RequestOutcome::Succeeded),
                status_code: Some(200),
                transport: Some("http_sse".to_owned()),
                attempt_index: Some(1),
                response_id: Some("resp_observe_success".to_owned()),
                upstream_request_id: Some("upstream_req_success".to_owned()),
                search: Some("upstream-model".to_owned()),
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("fully filtered usage page");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.items[0].id, "req_observe_success");
    assert_eq!(filtered.items[0].service_tier.as_deref(), Some("priority"));

    let other_outcome = store
        .list_usage_records(admin_observability::UsageQuery {
            status: Default::default(),
            range,
            filter: admin_observability::UsageFilter {
                outcome: Some(
                    admin_observability::RequestOutcome::new("provider_future_state")
                        .expect("bounded other outcome"),
                ),
                ..admin_observability::UsageFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("other outcome filter should reach PostgreSQL");
    assert_eq!(other_outcome.total, 0);
    assert!(other_outcome.items.is_empty());

    let detail = store
        .usage_record_detail("req_observe_success", &ProviderScope::Builtin)
        .await
        .expect("admin usage detail");
    assert_eq!(
        detail.request.outcome,
        admin_observability::RequestOutcome::Succeeded
    );
    assert_eq!(detail.request.service_tier.as_deref(), Some("priority"));
    assert_eq!(detail.request.routing_scope, "groups");
    assert_eq!(detail.request.routing_group_refs, ["grp_history"]);
    assert_eq!(
        detail.request.routing_group_names_snapshot,
        ["Historical group"]
    );
    assert_eq!(
        detail.request.upstream_request_id.as_deref(),
        Some("upstream_req_success")
    );
    assert_eq!(detail.attempts.len(), 1);
    assert_eq!(detail.attempts[0].downstream_committed, Some(true));
    assert_eq!(
        detail.attempts[0].outcome,
        admin_observability::RequestOutcome::Succeeded
    );
    let failed = store
        .usage_record_detail("req_observe_failed", &ProviderScope::Builtin)
        .await
        .expect("failed usage detail");
    assert_eq!(failed.attempts.len(), 2);
    assert_eq!(failed.attempts[0].downstream_committed, None);
    assert_eq!(failed.attempts[1].downstream_committed, Some(false));
    assert!(
        store
            .usage_record_detail("req_observe_uncommitted", &ProviderScope::Builtin)
            .await
            .is_ok()
    );

    let overview = store
        .usage_insights_observation(
            range,
            admin_observability::UsageFilter::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .expect("admin usage overview");
    assert_eq!(overview.range, range);
    assert_eq!(overview.providers[0].provider_kind, "openai");
    assert_eq!(overview.attempts.costs[0].amount.as_str(), "1.25");

    let diagnostics = store
        .usage_diagnostics(
            range,
            admin_observability::UsageFilter::default(),
            admin_observability::DiagnosticDimension::Account,
            100,
        )
        .await
        .expect("admin diagnostics")
        .items;
    assert_eq!(diagnostics[0].key, "acct_observe");
    assert_eq!(diagnostics[0].name, "primary");
    assert_eq!(
        diagnostics[0].account_email.as_deref(),
        Some("account@example.invalid")
    );
    assert_eq!(diagnostics[0].cost_coverage.provider_reported_count, 1);
    assert_eq!(diagnostics[0].costs[0].amount.as_str(), "1.25");

    let errors = store
        .list_ops_errors(admin_observability::OpsErrorQuery {
            range,
            filter: admin_observability::OpsErrorFilter {
                request_id: Some("req_observe_failed".to_owned()),
                provider_kind: Some("openai".to_owned()),
                provider_account_ref: Some("acct_observe".to_owned()),
                operation: Some("responses".to_owned()),
                model: Some("upstream-model".to_owned()),
                status_code: Some(429),
                search: Some("req_observe_failed".to_owned()),
                ..admin_observability::OpsErrorFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("admin ops errors");
    assert_eq!(errors.total, 2);
    assert!(errors.items.iter().all(|item| item.occurred_at <= now));

    let deep_errors = store
        .list_ops_errors(admin_observability::OpsErrorQuery {
            range,
            filter: admin_observability::OpsErrorFilter::default(),
            current_page: 129,
            page_size: ObservabilityPageSize::new(1).expect("page size"),
        })
        .await
        .expect("direct deep ops page");
    assert_eq!(deep_errors.current_page, 129);
    assert_eq!(deep_errors.page_size, 1);
    assert_eq!(deep_errors.total, 2);
    assert!(deep_errors.items.is_empty());

    for filter in [
        admin_observability::OpsErrorFilter {
            client_api_key_ref: Some("missing-key".to_owned()),
            ..admin_observability::OpsErrorFilter::default()
        },
        admin_observability::OpsErrorFilter {
            operation: Some("missing-operation".to_owned()),
            ..admin_observability::OpsErrorFilter::default()
        },
        admin_observability::OpsErrorFilter {
            transport: Some("missing-transport".to_owned()),
            ..admin_observability::OpsErrorFilter::default()
        },
        admin_observability::OpsErrorFilter {
            attempt_index: Some(99),
            ..admin_observability::OpsErrorFilter::default()
        },
        admin_observability::OpsErrorFilter {
            response_id: Some("missing-response".to_owned()),
            ..admin_observability::OpsErrorFilter::default()
        },
        admin_observability::OpsErrorFilter {
            upstream_request_id: Some("missing-upstream-request".to_owned()),
            ..admin_observability::OpsErrorFilter::default()
        },
    ] {
        let page = store
            .list_ops_errors(admin_observability::OpsErrorQuery {
                range,
                filter,
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).expect("page size"),
            })
            .await
            .expect("fully forwarded ops filter");
        assert_eq!(page.total, 0);
    }

    database.close().await;
}

#[tokio::test]
async fn dashboard_summary_totals_include_history_outside_selected_range() {
    let Some(database) = TestDatabase::create("observability_dashboard_totals").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    sqlx::query(
        "update model_requests
         set started_at = $1 - interval '2 hours'
         where id = 'req_observe_success'",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .expect("move historical request outside selected range");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);

    let dashboard = repository
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("dashboard summary");
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        2
    );
    assert!(dashboard.account_usage.is_empty());

    let explicit_account_usage = repository
        .provider_account_usage(
            ProviderAccountUsageQuery::for_accounts(range, vec!["acct_observe".to_owned()])
                .expect("account usage query"),
        )
        .await
        .expect("provider account usage");
    assert_eq!(explicit_account_usage.len(), 1);
    assert_eq!(explicit_account_usage[0].request_count, 0);

    assert_eq!(
        (
            dashboard.totals.request_count,
            dashboard.totals.input_tokens,
            dashboard.totals.cached_input_tokens,
            dashboard.totals.total_tokens,
        ),
        (3, 100, 40, 120),
    );
    assert_eq!(
        dashboard
            .totals
            .billing_usd
            .as_ref()
            .map(|amount| amount.as_str()),
        Some("1.25"),
    );

    database.close().await;
}

#[tokio::test]
async fn dashboard_summary_should_load_yesterday_without_widening_today() {
    let Some(database) = TestDatabase::create("dashboard_yesterday").await else {
        return;
    };
    let timezone = gateway_core::time::DeploymentTimeZone::default();
    let end = timezone.day_start(Utc::now()).unwrap() + TimeDelta::hours(12);
    seed_observability_facts(&database.pool, end).await.unwrap();
    let range = admin_observability::TimeRange::calendar_at(
        admin_observability::CalendarPeriod::Today,
        end,
        timezone,
    )
    .unwrap();
    let query = admin_observability::DashboardQuery::new(range, timezone).unwrap();
    sqlx::query("update model_requests set started_at=$1,completed_at=$1 + interval '1 minute' where id='req_observe_success'")
        .bind(query.yesterday_range.start + TimeDelta::hours(1)).execute(&database.pool).await.unwrap();
    sqlx::query("update model_requests set started_at=$1,completed_at=$1 + interval '1 minute' where id='req_observe_uncommitted'")
        .bind(query.yesterday_range.start - TimeDelta::hours(1)).execute(&database.pool).await.unwrap();
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);
    let result = repository
        .dashboard_summary(query.clone(), end)
        .await
        .unwrap();
    assert_eq!(result.yesterday.request_count, 1);
    assert_eq!(result.yesterday.input_tokens, 100);
    assert_eq!(result.yesterday.output_tokens, 20);
    assert_eq!(result.yesterday.cached_input_tokens, 40);
    assert_eq!(result.yesterday.total_tokens, 120);
    assert_eq!(
        result
            .trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        1
    );
    assert!(
        result
            .trend
            .iter()
            .all(|point| point.bucket_start >= range.start)
    );
    assert_eq!(result.recent_requests.len(), 0);

    // 昨日迟到修正经过同一聚合管道更新，不能固化为跨日缓存
    sqlx::query("update model_requests set input_tokens=200,total_tokens=220 where id='req_observe_success'")
        .execute(&database.pool).await.unwrap();
    super::drain_analytics(&database.pool).await;
    let updated = repository.dashboard_summary(query, end).await.unwrap();
    assert_eq!(updated.yesterday.input_tokens, 200);
    assert_eq!(updated.yesterday.total_tokens, 220);
}

#[tokio::test]
async fn observability_queries_preserve_request_account_cost_and_diagnostic_facts() {
    let Some(database) = TestDatabase::create("observability").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now)
        .await
        .expect("seed observability facts");
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1))
        .expect("observability range");
    super::drain_analytics(&database.pool).await;
    let repository = observability_repository(&database.pool);

    let dashboard = repository
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange {
                    start: range.start,
                    end: range.end,
                },
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .expect("dashboard summary");
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        3
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.success_count)
            .sum::<u64>(),
        2
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.failure_count)
            .sum::<u64>(),
        1
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.caller_error_count)
            .sum::<u64>(),
        0
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.cache_eligible_request_count)
            .sum::<u64>(),
        1
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.cache_hit_request_count)
            .sum::<u64>(),
        1
    );
    assert_percentile(
        Some(
            dashboard
                .trend
                .iter()
                .find_map(|point| point.metrics.latency_percentiles.p50_ms)
                .expect("latency p50")
                .as_f64(),
        ),
        Some(900.0),
    );
    assert_percentile(
        Some(
            dashboard
                .trend
                .iter()
                .find_map(|point| point.metrics.latency_percentiles.p95_ms)
                .expect("latency p95")
                .as_f64(),
        ),
        Some(900.0),
    );
    assert_percentile(
        Some(
            dashboard
                .trend
                .iter()
                .find_map(|point| point.metrics.latency_percentiles.p99_ms)
                .expect("latency p99")
                .as_f64(),
        ),
        Some(900.0),
    );
    assert_percentile(
        Some(
            dashboard
                .trend
                .iter()
                .find_map(|point| point.metrics.first_token_latency_percentiles.p50_ms)
                .expect("first token p50")
                .as_f64(),
        ),
        Some(120.0),
    );
    assert_eq!(dashboard.provider_accounts.total, 1);
    assert_eq!(dashboard.account_usage[0].request_count, 1);
    assert_eq!(dashboard.account_usage[0].request_buckets.len(), 24);
    assert_eq!(
        dashboard.account_usage[0]
            .request_buckets
            .iter()
            .map(|bucket| bucket.request_count)
            .sum::<u64>(),
        1,
    );
    assert_eq!(dashboard.recent_requests.len(), 1);
    assert_eq!(dashboard.recent_requests[0].id, "req_observe_success");
    assert_eq!(
        dashboard.recent_requests[0].service_tier.as_deref(),
        Some("priority")
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.request_count)
            .sum::<u64>(),
        3
    );
    assert_eq!(
        dashboard
            .trend
            .iter()
            .map(|point| point.metrics.failure_count)
            .sum::<u64>(),
        1
    );

    let account_usage = repository
        .provider_account_usage(
            ProviderAccountUsageQuery::for_accounts(range, vec!["acct_observe".to_owned()])
                .expect("account usage query")
                .with_hourly_request_buckets()
                .expect("account request timeline"),
        )
        .await
        .expect("provider account usage");
    assert_eq!(account_usage[0].request_count, 1);
    assert_eq!(account_usage[0].authentication_kind, "oauth");
    assert_eq!(account_usage[0].models[0].request_count, 1);
    assert_eq!(account_usage[0].cost_coverage.provider_reported_count, 1);
    assert_eq!(account_usage[0].cost_coverage.unavailable_count, 0);
    assert_eq!(account_usage[0].costs[0].amount.as_str(), "1.25");
    assert_eq!(
        account_usage[0]
            .request_buckets
            .iter()
            .map(|bucket| bucket.request_count)
            .sum::<u64>(),
        1,
    );
    assert_eq!(
        (
            account_usage[0].image_input_tokens,
            account_usage[0].image_output_tokens,
            account_usage[0].image_request_count,
            account_usage[0].image_request_failed_count,
            account_usage[0].models[0].image_request_count,
            account_usage[0].models[0].image_request_failed_count,
        ),
        (Some(31), Some(9), 1, 0, 1, 0)
    );

    let usage_page = repository
        .list_usage_records(UsageRecordQuery {
            status: Default::default(),
            range,
            filter: UsageRecordFilter {
                provider_account_ref: Some("acct_observe".to_owned()),
                ..UsageRecordFilter::default()
            },
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("usage records");
    assert_eq!(usage_page.total, 1);
    let successful_image = usage_page
        .items
        .iter()
        .find(|record| record.id == "req_observe_success")
        .expect("successful image usage record");
    assert_eq!(
        (
            successful_image.service_tier.as_deref(),
            successful_image
                .provider_account_authentication_kind
                .as_deref(),
            successful_image.image_input_tokens,
            successful_image.image_output_tokens,
        ),
        (Some("priority"), Some("oauth"), Some(31), Some(9))
    );

    let successful_detail = repository
        .usage_record_detail("req_observe_success")
        .await
        .expect("successful usage detail");
    assert_eq!(
        (
            successful_detail.request.websocket_pool.as_deref(),
            successful_detail.request.image_generation_requested,
            successful_detail.request.image_generation_succeeded,
        ),
        (Some("reuse"), true, Some(true))
    );

    assert!(
        repository
            .usage_record_detail("req_observe_failed")
            .await
            .is_ok()
    );

    let overview = repository
        .usage_insights_observation(
            range,
            UsageRecordFilter::default(),
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .expect("usage summary");
    assert_eq!(overview.attempts.attempt_count, 4);
    assert_eq!(overview.attempts.failure_count, 2);
    assert_eq!(overview.requests.request_count, 3);
    assert_eq!(overview.requests.failure_count, 1);
    assert_eq!(
        (
            overview.providers[0].request_count,
            overview.providers[0].attempt_count,
            overview.providers[0].failure_count,
            overview.providers[0].total_tokens,
        ),
        (3, 4, 1, 120),
    );

    let succeeded = repository
        .usage_insights_observation(
            range,
            UsageRecordFilter {
                outcome: Some("succeeded".to_owned()),
                ..UsageRecordFilter::default()
            },
            gateway_admin::model::observability::Granularity::Hour,
            true,
        )
        .await
        .map(|snapshot| snapshot.overview)
        .expect("filtered usage summary");
    assert_eq!(succeeded.requests.cache_eligible_request_count, 1);
    assert_eq!(succeeded.requests.cache_hit_request_count, 1);
    assert_eq!(
        succeeded.requests.cache_hit_request_count,
        succeeded.requests.cache_eligible_request_count
    );
    assert_percentile(
        succeeded
            .requests
            .latency_percentiles
            .p50_ms
            .map(|value| value.as_f64()),
        Some(900.0),
    );

    let diagnostics = repository
        .usage_diagnostics(
            range,
            UsageRecordFilter::default(),
            DiagnosticDimension::Account,
            100,
        )
        .await
        .expect("usage diagnostics")
        .items;
    assert_eq!(diagnostics[0].key, "acct_observe");
    assert_eq!(diagnostics[0].name, "primary");
    assert_eq!(
        diagnostics[0].account_email.as_deref(),
        Some("account@example.invalid")
    );
    assert_eq!(diagnostics[0].request_count, 3);
    assert_eq!(diagnostics[0].success_count, 2);
    assert_eq!(diagnostics[0].failure_count, 1);
    assert_eq!(diagnostics[0].retry_count, 1);
    assert_eq!(diagnostics[0].costs[0].amount.as_str(), "1.25");

    let errors = repository
        .list_ops_errors(OpsErrorQuery {
            range,
            filter: OpsErrorFilter::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(10).expect("page size"),
        })
        .await
        .expect("ops errors");
    assert_eq!(errors.total, 2);
    let request_error = errors
        .items
        .iter()
        .find(|error| error.source == "model_request")
        .expect("request error");
    assert_eq!(request_error.client_status_code, Some(502));
    assert_eq!(request_error.upstream_status_code, Some(429));
    assert_eq!(request_error.client_ip.as_deref(), Some("203.0.113.9"));
    assert_eq!(
        request_error.user_agent.as_deref(),
        Some("codex-cli/0.144.0")
    );
    assert_eq!(
        request_error.requested_model_id.as_deref(),
        Some("public-model")
    );
    let attempt_error = errors
        .items
        .iter()
        .find(|error| error.source == "ops_event")
        .expect("attempt error");
    assert_eq!(attempt_error.client_status_code, None);
    assert_eq!(attempt_error.upstream_status_code, Some(429));
    for (client_status_code, upstream_status_code, expected) in [
        (Some(502), Some(429), 1),
        (Some(429), None, 0),
        (None, Some(429), 2),
        (Some(502), Some(502), 0),
    ] {
        let page = repository
            .list_ops_errors(OpsErrorQuery {
                range,
                filter: OpsErrorFilter {
                    client_status_code,
                    upstream_status_code,
                    ..Default::default()
                },
                current_page: 1,
                page_size: ObservabilityPageSize::new(10).unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(page.total, expected);
        assert_eq!(page.items.len() as u64, expected);
    }
    assert_eq!(attempt_error.endpoint.as_deref(), Some("/v1/responses"));
    assert_eq!(attempt_error.client_ip.as_deref(), Some("203.0.113.9"));
    assert_eq!(
        attempt_error.user_agent.as_deref(),
        Some("codex-cli/0.144.0")
    );

    database.close().await;
}

async fn seed_observability_facts(
    pool: &PgPool,
    now: chrono::DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, email, upstream_user_id,
           upstream_account_id, plan_type, authentication_kind,
           provider_credentials_json, credential_revision,
           has_refresh_token, access_token_expires_at, enabled, credential_state,
           credential_observed_at, created_at, updated_at
         ) values (
           'acct_observe', 'openai', 'primary', 'account@example.invalid',
           'user-observe', null, 'pro', 'oauth', '{}'::jsonb, 1, false, $1 + interval '1 day',
           true, 'ready', $1, $1, $1
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, outcome, client_status_code, input_tokens, output_tokens, total_tokens, cost_source, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           'req_observe_uncommitted', 'key_observe', 'responses', 'http_sse', 'public-model', 'openai', 'acct_observe', 'upstream-model', 'http_sse', 1, 'sent', 'succeeded', 200, 900, 900, 1800, 'unavailable', $1 - interval '15 minutes', $1 + interval '10 minutes', $1 - interval '14 minutes',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'account', jsonb_build_object(
             'name', 'primary',
             'email', 'account@example.invalid',
             'authenticationKind', 'oauth',
             'planTypeSnapshot', 'pro'),
           'timings', jsonb_build_object(
             'local', jsonb_build_object(
               'latencyMs', 650)),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, service_tier, attempt_count, upstream_send_state, downstream_committed_at, outcome, client_status_code, upstream_status_code, client_response_id, upstream_request_id, upstream_response_id, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_output_tokens, image_input_tokens, image_output_tokens, total_tokens, image_generation_requested, image_generation_succeeded, cost_source, cost_amount, cost_currency, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           'req_observe_success', 'key_observe', 'responses', 'http_sse', 'public-model', 'openai', 'acct_observe', 'upstream-model', 'http_sse', 'priority', 1, 'sent', $1 - interval '19 minutes', 'succeeded', 200, 200, 'resp_observe_success', 'upstream_req_success', 'upstream_resp_success', 100, 20, 40, 3, 5, 31, 9, 120, true, true, 'provider_reported', 1.25, 'USD', $1 - interval '20 minutes', $1 + interval '10 minutes', $1 - interval '19 minutes',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'transport', jsonb_build_object(
             'websocketPool', 'reuse'),
           'account', jsonb_build_object(
             'name', 'primary',
             'email', 'account@example.invalid',
             'authenticationKind', 'oauth',
             'planTypeSnapshot', 'pro'),
           'timings', jsonb_build_object(
             'local', jsonb_build_object(
               'firstTokenMs', 120,
               'latencyMs', 900)),
           'routing', jsonb_build_object(
             'scope', 'groups',
             'groupRefs', array['grp_history'],
             'groupNamesSnapshot', jsonb_build_array('Historical group'))))
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, service_tier, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, outcome, client_status_code, upstream_status_code, error_kind, input_tokens, cached_input_tokens, image_generation_requested, image_generation_succeeded, cost_source, request_kind, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           'req_observe_failed', 'key_observe', 'responses', 'http_sse', 'public-model', 'priority', 'openai', 'acct_observe', 'upstream-model', 'http_sse', 2, 'sent', 'failed', 502, 429, 'rate_limited', 0, 0, true, false, 'unavailable', 'root', $1 - interval '10 minutes', $1 + interval '20 minutes', $1 - interval '9 minutes',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'clientIp', '203.0.113.9',
             'userAgent', 'codex-cli/0.144.0',
             'reasoningEffort', 'medium',
             'reasoningPreset', null,
             'subagentKind', null,
             'compact', false),
           'account', jsonb_build_object(
             'name', 'primary',
             'email', 'account@example.invalid',
             'authenticationKind', 'oauth',
             'planTypeSnapshot', 'pro'),
           'error', jsonb_build_object(
             'providerErrorCode', 'rate_limit',
             'message', 'upstream limited',
             'retryAfterMs', 1000),
           'timings', jsonb_build_object(
             'local', jsonb_build_object(
               'latencyMs', 700)),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into ops_events (
           id, model_request_id, attempt_index, level, component, operation,
           provider_kind,
           provider_account_ref, upstream_model_id, failure_kind, status_code,
           provider_account_name_snapshot, provider_account_email_snapshot,
           provider_account_authentication_kind_snapshot,
           provider_error_code, retry_after_ms, latency_ms, message, created_at
         ) values (
           'ops_observe_retry', 'req_observe_failed', 1, 'warning', 'routing', 'responses',
           'openai', 'acct_observe',
           'upstream-model', 'rate_limited', 429,
           'primary', 'account@example.invalid', 'oauth',
           'rate_limit', 1000, 300,
           'first account was limited', $1 - interval '9 minutes 30 seconds'
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn seed_calculated_billing_facts(
    pool: &PgPool,
    now: chrono::DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, downstream_committed_at, outcome, client_status_code, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, total_tokens, service_tier, cost_source, cost_amount, cost_currency, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           'req_observe_calculated', 'key_observe', 'responses', 'http_sse', 'public-model', 'openai', 'acct_observe', 'gpt-5.5', 'http_sse', 1, 'sent', $1 - interval '29 minutes', 'succeeded', 200, 800, 200, 0, 0, 1000, 'priority', 'calculated', 1.25, 'USD', $1 - interval '30 minutes', $1 + interval '10 minutes', $1 - interval '29 minutes',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'account', jsonb_build_object(
             'name', 'primary',
             'email', 'account@example.invalid',
             'authenticationKind', 'oauth',
             'planTypeSnapshot', 'pro'),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, outcome, client_status_code, input_tokens, output_tokens, total_tokens, cost_source, cost_amount, cost_currency, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           'req_observe_calculated_uncommitted', 'key_observe', 'responses', 'http_sse', 'public-model', 'openai', 'acct_observe', 'gpt-5.5', 'http_sse', 1, 'sent', 'succeeded', 200, 800, 200, 1000, 'calculated', 1.25, 'USD', $1 - interval '40 minutes', $1 + interval '10 minutes', $1 - interval '39 minutes',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'account', jsonb_build_object(
             'name', 'primary',
             'email', 'account@example.invalid',
             'authenticationKind', 'oauth',
             'planTypeSnapshot', 'pro'),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn calendar_trends_share_exact_day_boundaries_for_requests_costs_and_empty_buckets() {
    use gateway_core::time::DeploymentTimeZone;
    for (name, at) in [
        ("America/New_York", "2026-11-01T05:30:00Z"),
        ("America/Havana", "2026-11-01T04:30:00Z"),
        ("Asia/Kathmandu", "2026-10-01T00:00:00Z"),
    ] {
        let Some(database) = TestDatabase::create("calendar_trends").await else {
            return;
        };
        let timezone: DeploymentTimeZone = name.parse().unwrap();
        let at: chrono::DateTime<Utc> = at.parse().unwrap();
        seed_observability_facts(&database.pool, at).await.unwrap();
        seed_calculated_billing_facts(&database.pool, at)
            .await
            .unwrap();
        sqlx::query(
            "update model_requests set started_at = $1, completed_at = $1 + interval '1 second'",
        )
        .bind(at)
        .execute(&database.pool)
        .await
        .unwrap();
        let range =
            admin_observability::TimeRange::new(at - TimeDelta::days(32), at + TimeDelta::days(1))
                .unwrap();
        super::drain_analytics(&database.pool).await;
        let store = admin_observability_store(&database.pool).with_timezone(timezone);
        let points = store
            .usage_trend(
                range,
                Default::default(),
                admin_observability::Granularity::Day,
            )
            .await
            .expect("calendar trend");
        let populated = points.iter().find(|p| p.metrics.request_count > 0).unwrap();
        assert_eq!(
            populated.bucket_start,
            timezone.day_start(at).unwrap(),
            "{name}"
        );
        assert_eq!(populated.metrics.request_count, 5);
        assert_eq!(populated.costs[0].amount.as_str(), "2.5");
        let mut boundary = timezone.day_start(range.start).unwrap();
        for point in &points {
            assert_eq!(point.bucket_start, boundary, "{name}");
            boundary = timezone.days_after(boundary, 1).unwrap();
        }
        let facts = store
            .usage_insights_observation(
                range,
                Default::default(),
                admin_observability::Granularity::Day,
                true,
            )
            .await
            .expect("calendar cost buckets");
        let facts = facts
            .costs
            .into_iter()
            .filter(|point| point.standard_amount.is_some())
            .collect::<Vec<_>>();
        // 只有完整交付的 calculated 费用参与情景费用投影
        assert_eq!(facts.len(), 1);
        assert!(
            facts
                .iter()
                .all(|fact| fact.bucket_start == populated.bucket_start)
        );
        database.close().await;
    }
}

#[tokio::test]
async fn account_hourly_buckets_use_utc_hours_independently_of_calendar_metrics() {
    use admin_observability::CalendarPeriod;
    use gateway_core::time::DeploymentTimeZone;
    for (name, end, early, metrics_count, hourly_count) in [
        (
            "America/New_York",
            "2026-11-02T04:59:00Z",
            "2026-11-01T04:10:00Z",
            2,
            1,
        ),
        (
            "America/New_York",
            "2026-03-09T03:59:00Z",
            "2026-03-08T04:10:00Z",
            1,
            2,
        ),
        (
            "Asia/Kathmandu",
            "2026-10-01T04:20:00Z",
            "2026-09-30T18:05:00Z",
            1,
            2,
        ),
        ("UTC", "2026-10-02T00:00:00Z", "2026-10-01T23:10:00Z", 0, 2),
    ] {
        let Some(database) = TestDatabase::create("account_hourly_calendar").await else {
            return;
        };
        let timezone: DeploymentTimeZone = name.parse().unwrap();
        let end: chrono::DateTime<Utc> = end.parse().unwrap();
        let early: chrono::DateTime<Utc> = early.parse().unwrap();
        seed_observability_facts(&database.pool, end).await.unwrap();
        seed_calculated_billing_facts(&database.pool, end)
            .await
            .unwrap();
        sqlx::query(
            "update model_requests set started_at = $1, completed_at = $1 + interval '1 second',
               downstream_committed_at = $1 where id = 'req_observe_success'",
        )
        .bind(early)
        .execute(&database.pool)
        .await
        .unwrap();
        let range =
            admin_observability::TimeRange::calendar_at(CalendarPeriod::Today, end, timezone)
                .unwrap();
        super::drain_analytics(&database.pool).await;
        let dashboard = admin_observability_store(&database.pool)
            .with_timezone(timezone)
            .dashboard_summary(
                admin_observability::DashboardQuery::new(
                    admin_observability::TimeRange {
                        start: range.start,
                        end: range.end,
                    },
                    Default::default(),
                )
                .expect("dashboard query"),
                end,
            )
            .await
            .expect("calendar dashboard supports variable day lengths");
        assert_eq!(
            dashboard
                .account_usage
                .iter()
                .map(|account| account.request_count)
                .sum::<u64>(),
            metrics_count,
            "{name} {end}"
        );
        let accounts = observability_repository(&database.pool)
            .provider_account_usage(
                ProviderAccountUsageQuery::for_accounts(
                    ObservabilityRange {
                        start: range.start,
                        end,
                    },
                    vec!["acct_observe".to_owned()],
                )
                .unwrap()
                .with_hourly_request_buckets()
                .unwrap(),
            )
            .await
            .expect("hourly buckets are separate from calendar metrics");
        assert_eq!(accounts[0].request_count, metrics_count, "{name}");
        let buckets = &accounts[0].request_buckets;
        assert_eq!(buckets.len(), 24);
        assert_eq!(
            buckets
                .iter()
                .map(|bucket| bucket.request_count)
                .sum::<u64>(),
            hourly_count,
            "{name}"
        );
        let current_hour =
            chrono::DateTime::from_timestamp(end.timestamp().div_euclid(3600) * 3600, 0).unwrap();
        for (index, bucket) in buckets.iter().enumerate() {
            assert_eq!(
                bucket.bucket_start,
                current_hour - TimeDelta::hours(23 - index as i64)
            );
        }
        if end == current_hour {
            assert_eq!(buckets.last().unwrap().request_count, 0);
        }
        database.close().await;
    }
}

#[tokio::test]
async fn dashboard_shares_bounded_account_reads_for_status_and_capacity() {
    use gateway_admin::{
        model::{
            PageSize,
            accounts::{AccountListQuery, AccountStatus},
        },
        ports::store::AccountStore as _,
    };
    use std::sync::atomic::Ordering::Relaxed;
    let Some(database) = TestDatabase::create("dashboard_shared_state").await else {
        return;
    };
    let Some(redis_url) = crate::support::test_env("CPR_TEST_REDIS_URL") else {
        database.close().await;
        return;
    };
    use gateway_store::redis::{
        CredentialBoundedLeaseAcquisition, CredentialBoundedLeaseRequest,
        CredentialLeaseRepository as _, CredentialLeaseScope, RedisCredentialLeaseRepository,
    };
    let connection = redis::Client::open(redis_url)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let namespace = format!("dashboard-shared-{}", uuid::Uuid::new_v4());
    let runtime = RedisCredentialLeaseRepository::new(connection.clone(), &namespace).unwrap();
    let cooldowns =
        gateway_store::redis::RedisCredentialCooldownRepository::new(connection, &namespace)
            .unwrap();
    let until = SystemTime::now() + Duration::from_secs(60);
    for (id, revision) in [
        ("acct_shared_1", 1),
        ("acct_shared_2", 1),
        ("acct_shared_3", 2),
        ("acct_shared_4", 1),
    ] {
        cooldowns
            .put_scoped_if_later(
                ProviderScopedCooldown::new(
                    ProviderAccountId::new(id).unwrap(),
                    CredentialRevision::new(revision).unwrap(),
                    ProviderCooldownScope::upstream_model(
                        gateway_core::routing::UpstreamModelId::new("model-a").unwrap(),
                    ),
                    until,
                )
                .with_rate_limited_until(Some(until)),
            )
            .await
            .unwrap();
    }
    cooldowns
        .put_if_later(ProviderCooldown::new(
            ProviderAccountId::new("acct_shared_5").unwrap(),
            CredentialRevision::new(2).unwrap(),
            until,
        ))
        .await
        .unwrap();
    let request = CredentialBoundedLeaseRequest {
        queue_claim: Default::default(),
        scope: CredentialLeaseScope::ProviderAccount,
        resource_id: "acct_shared_1".to_owned(),
        owner_id: "dashboard-test".to_owned(),
        max_concurrent: 3,
        rpm_limit: 0,
        ttl: Duration::from_secs(60),
    };
    let CredentialBoundedLeaseAcquisition::Acquired(lease) =
        runtime.try_acquire_bounded_lease(&request).await.unwrap()
    else {
        panic!("test lease capacity")
    };
    let now = Utc::now();
    sqlx::query(
        "insert into provider_accounts (
            id, provider_kind, name, upstream_user_id, authentication_kind,
            provider_credentials_json, credential_revision, has_refresh_token,
            enabled, concurrency_limit, credential_state, quota_access_state,
            quota_access_observed_at, credential_observed_at, created_at, updated_at
         ) select 'acct_shared_' || n, 'openai', 'account ' || n, 'user-shared-' || n, 'oauth',
                  '{}'::jsonb, 1, false, true, case when n % 2 = 0 then 3 else null end,
                  'ready', 'allowed', $1, $1, $1, $1
           from generate_series(1, 1000) n",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query("update provider_accounts set quota_paused = true where id = 'acct_shared_4'")
        .execute(&database.pool)
        .await
        .unwrap();
    let runtime = Arc::new(DashboardRuntime {
        redis: Some(gateway_store::redis::RedisAdminAccountRuntimeStore::new(
            cooldowns, runtime,
        )),
        ..Default::default()
    });
    let store = gateway_store::postgres::PgAdminObservabilityStore::new(
        database.pool.clone(),
        Some(runtime.clone()),
        observability_query_budget(),
    );
    super::drain_analytics(&database.pool).await;
    let observation = store
        .dashboard_summary(
            admin_observability::DashboardQuery::new(
                admin_observability::TimeRange::new(now - TimeDelta::hours(1), now).unwrap(),
                Default::default(),
            )
            .expect("dashboard query"),
            now,
        )
        .await
        .unwrap();
    // 单模型受限不扣除默认或覆盖容量，旧凭据限流失效，暂停与整号冷却仍扣除容量
    assert_eq!(observation.provider_accounts.normal, 996);
    assert_eq!(observation.provider_accounts.rate_limited, 4);
    assert_eq!(observation.provider_accounts.quota_paused, 0);
    let slots = observation.runtime_slots;
    assert_eq!(slots.available_accounts, 998);
    assert_eq!(
        (
            slots.inherited_accounts,
            slots.overridden_slots,
            slots.used_slots
        ),
        (499, 1497, Some(1))
    );
    assert_eq!(
        runtime.reads.load(Relaxed),
        1000,
        "summary and slots share one read per account"
    );
    let peak = runtime.peak.load(Relaxed);
    assert!(
        (2..=128).contains(&peak),
        "account reads must be batched and bounded: {peak}"
    );
    let page = super::admin_account_store(&database.pool)
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(10).unwrap(),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: Some(AccountStatus::RateLimited),
                sort: Vec::new(),
            },
            gateway_admin::ports::store::AccountListContext {
                runtime: runtime
                    .redis
                    .as_ref()
                    .unwrap()
                    .active_rate_limits()
                    .await
                    .unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.summary, observation.provider_accounts);
    assert_eq!(page.total, 4);
    assert_eq!(page.items.len(), 4);
    for item in page.items {
        assert_eq!(item.projection.status, AccountStatus::RateLimited);
        assert_eq!(
            item.projection.cooldown.is_some(),
            item.account.id == "acct_shared_5"
        );
    }
    lease.release().await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn observability_store_executes_caller_selection_without_replacing_policy() {
    use admin_observability::{
        DashboardQuery, Granularity, RequestOutcome, TimeRange, UsageFilter,
    };
    let Some(database) = TestDatabase::create("observability_caller_selection").await else {
        return;
    };
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-07T12:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    seed_observability_facts(&database.pool, now).await.unwrap();
    seed_calculated_billing_facts(&database.pool, now)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_accounts (
            id, provider_kind, name, upstream_user_id, authentication_kind,
            provider_credentials_json, credential_revision, has_refresh_token,
            enabled, credential_state, credential_observed_at, created_at, updated_at
         ) values ('acct_other', 'openai', 'other', 'user-other', 'oauth',
                   '{}'::jsonb, 1, false, true, 'ready', $1, $1, $1)",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .unwrap();
    let range = TimeRange::new(now - TimeDelta::hours(1), now + TimeDelta::hours(1)).unwrap();
    super::drain_analytics(&database.pool).await;
    let store = admin_observability_store(&database.pool);
    let mut query = DashboardQuery::new(range, Default::default()).expect("dashboard query");
    query.account_limit = 1;
    query.recent_request_limit = 1;
    query.recent_request_filter = UsageFilter::default();
    query.granularity = Granularity::Hour;
    let dashboard = store.dashboard_summary(query.clone(), now).await.unwrap();
    assert_eq!(dashboard.account_usage.len(), 1);
    assert_eq!(dashboard.recent_requests.len(), 1);
    assert_eq!(dashboard.trend.len(), 3);
    assert!(
        dashboard
            .trend
            .iter()
            .all(|point| point.granularity == Granularity::Hour)
    );
    query.recent_request_filter.request_id = Some("req_observe_calculated".to_owned());
    let selected = store.dashboard_summary(query.clone(), now).await.unwrap();
    assert_eq!(selected.recent_requests.len(), 1);
    assert_eq!(selected.recent_requests[0].id, "req_observe_calculated");
    // 用量列表仍只展示完成交付的事实，传入筛选不能扩大这条持久化合同
    query.recent_request_filter = UsageFilter {
        outcome: Some(RequestOutcome::Failed),
        ..UsageFilter::default()
    };
    assert!(
        store
            .dashboard_summary(query, now)
            .await
            .unwrap()
            .recent_requests
            .is_empty()
    );
    for granularity in [Granularity::Hour, Granularity::Day] {
        let trend = store
            .usage_trend(range, UsageFilter::default(), granularity)
            .await
            .unwrap();
        let facts = store
            .usage_insights_observation(range, UsageFilter::default(), granularity, true)
            .await
            .unwrap();
        let facts = facts
            .costs
            .into_iter()
            .filter(|point| point.standard_amount.is_some())
            .collect::<Vec<_>>();
        assert_eq!(facts.len(), 1);
        assert!(trend.iter().all(|point| point.granularity == granularity));
        assert!(
            trend
                .iter()
                .any(|point| point.bucket_start == facts[0].bucket_start
                    && point.metrics.request_count > 0)
        );
    }
    let diagnostics = store
        .usage_diagnostics(
            range,
            UsageFilter::default(),
            DiagnosticDimension::Status,
            1,
        )
        .await
        .unwrap();
    assert_eq!(diagnostics.items.len(), 1);
    assert_eq!(diagnostics.total_request_count, 5);
    for invalid_limit in [0, 101] {
        assert!(
            store
                .usage_diagnostics(
                    range,
                    UsageFilter::default(),
                    DiagnosticDimension::Status,
                    invalid_limit
                )
                .await
                .is_err()
        );
    }
    database.close().await;
}

fn assert_percentile(actual: Option<f64>, expected: Option<f64>) {
    match (actual, expected) {
        (Some(actual), Some(expected)) => assert!(
            (actual - expected).abs() <= expected.abs() * 0.03 + 1.0,
            "actual={actual}, expected={expected}"
        ),
        values => assert_eq!(values.0, values.1),
    }
}

#[tokio::test]
async fn builtin_ops_pages_and_exports_exclude_foreign_attempts_and_unknown_events() {
    use gateway_admin::model::diagnostics::DiagnosticTarget;

    let Some(database) = TestDatabase::create("builtin_ops").await else {
        return;
    };
    let now = Utc::now();
    seed_observability_facts(&database.pool, now).await.unwrap();
    sqlx::query("update ops_events set provider_kind='p-foreign' where id='ops_observe_retry'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into ops_events (id, level, component, operation, provider_kind,
             provider_account_ref, provider_account_name_snapshot, failure_kind, message, created_at)
         select id, 'warning', component, operation, platform, account,
                case when id='snapshot' then 'foreign account' end, 'unavailable', 'test',
                $1::timestamptz - minutes * interval '1 minute'
         from (values
              ('system', 'health', 'check', null, null, 1),
              ('unknown', 'unknown', 'check', null, null, 2),
              ('entry', 'request_entry', 'reject', null, null, 3),
              ('foreign', 'worker', 'run', 'p-foreign', null, 4),
              ('ambiguous', 'worker', 'run', null, 'acct_foreign', 5),
              ('other', 'account_probe', 'connection_test', 'unknown', null, 6),
              ('builtin', 'account_probe', 'connection_test', 'xai', 'acct_builtin', 7),
              ('snapshot', 'worker', 'run', null, null, 8),
              ('ingress', 'api', 'http_ingress', null, null, 9)
         ) v(id, component, operation, platform, account, minutes)",
    )
    .bind(now)
    .execute(&database.pool)
    .await
    .unwrap();

    let repository = observability_repository(&database.pool);
    let store = admin_observability_store(&database.pool);
    let range = ObservabilityRange::new(now - TimeDelta::hours(1), now).unwrap();
    let query = OpsErrorQuery {
        range,
        filter: OpsErrorFilter::default(),
        current_page: 1,
        page_size: ObservabilityPageSize::new(1).unwrap(),
    };
    for (i, expected) in ["system", "builtin", "req_observe_failed"]
        .iter()
        .enumerate()
    {
        let page = repository
            .list_ops_errors(OpsErrorQuery {
                current_page: u32::try_from(i + 1).unwrap(),
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].event_id, *expected);
    }
    for id in [
        "system",
        "builtin",
        "unknown",
        "entry",
        "ingress",
        "foreign",
        "ambiguous",
        "other",
        "snapshot",
        "ops_observe_retry",
    ] {
        let target = DiagnosticTarget::Operation(id.into());
        let errors = store
            .diagnostic_errors(&target, &ProviderScope::Builtin, 1)
            .await
            .unwrap();
        assert_eq!(
            errors.len(),
            usize::from(matches!(id, "system" | "builtin")),
            "{id}"
        );
        assert_eq!(
            store
                .diagnostic_errors(&target, &ProviderScope::All, 1)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    let filter = OpsErrorFilter {
        provider_kind: Some("p-foreign".into()),
        ..Default::default()
    };
    assert_eq!(
        repository
            .list_ops_errors(OpsErrorQuery { filter, ..query })
            .await
            .unwrap()
            .total,
        0
    );
    let id = "req_observe_failed";
    let detail = repository.usage_record_detail(id).await.unwrap();
    assert_eq!(detail.attempts.len(), 1);
    let audit = store
        .usage_record_detail(id, &ProviderScope::All)
        .await
        .unwrap();
    assert_eq!(audit.attempts.len(), 2);
    for (scope, total) in [(ProviderScope::Builtin, 0), (ProviderScope::All, 1)] {
        let page = repository
            .list_usage_records(UsageRecordQuery {
                range,
                current_page: 1,
                page_size: ObservabilityPageSize::new(1).unwrap(),
                filter: UsageRecordFilter {
                    scope,
                    request_id: Some(id.to_owned()),
                    attempt_index: Some(1),
                    ..Default::default()
                },
                status: admin_observability::UsageRecordStatus::Error(None),
            })
            .await
            .unwrap();
        assert_eq!(page.total, total);
    }
    let errors = store
        .diagnostic_errors(
            &DiagnosticTarget::Request(id.into()),
            &ProviderScope::Builtin,
            10,
        )
        .await
        .unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "model_request");
    database.close().await;
}

#[tokio::test]
async fn diagnostic_export_reads_exact_targets_and_prioritizes_final_error() {
    use gateway_admin::model::diagnostics::DiagnosticTarget;
    let Some(database) = TestDatabase::create("diagnostic_export").await else {
        return;
    };
    seed_observability_facts(&database.pool, Utc::now())
        .await
        .unwrap();
    let store = admin_observability_store(&database.pool);
    let target = DiagnosticTarget::Request("req_observe_failed".into());
    let errors = store
        .diagnostic_errors(&target, &ProviderScope::Builtin, 129)
        .await
        .unwrap();
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .iter()
            .all(|error| error.request_id.as_deref() == Some("req_observe_failed"))
    );
    assert_eq!(errors[0].source, "model_request");
    assert_eq!(
        store
            .diagnostic_errors(&target, &ProviderScope::Builtin, 1)
            .await
            .unwrap()[0]
            .source,
        "model_request"
    );
    assert!(
        store
            .diagnostic_errors(
                &DiagnosticTarget::Request("unrelated".into()),
                &ProviderScope::Builtin,
                129
            )
            .await
            .unwrap()
            .is_empty()
    );
    // 事件自己的平台不能覆盖关联请求的归属
    sqlx::query("update model_requests set provider_kind='p-sample',provider_origin='plugin' where id='req_observe_failed'")
        .execute(&database.pool).await.unwrap();
    let event = DiagnosticTarget::Operation("ops_observe_retry".into());
    assert!(
        store
            .diagnostic_errors(&event, &ProviderScope::Builtin, 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .diagnostic_errors(&target, &ProviderScope::Builtin, 129)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .diagnostic_errors(&target, &ProviderScope::All, 129)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(matches!(
        observability_repository(&database.pool)
            .usage_record_detail("req_observe_failed")
            .await,
        Err(gateway_store::StoreError::NotFound { .. })
    ));
    let detail = store
        .usage_record_detail("req_observe_failed", &ProviderScope::All)
        .await
        .unwrap();
    assert_eq!(detail.request.id, "req_observe_failed");
    sqlx::query("update ops_events set model_request_id = null, attempt_index = null where id = 'ops_observe_retry'")
        .execute(&database.pool)
        .await
        .unwrap();
    let errors = store
        .diagnostic_errors(&event, &ProviderScope::Builtin, 1)
        .await
        .unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event_id, "ops_observe_retry");
    assert!(errors[0].request_id.is_none());
    database.close().await;
}
