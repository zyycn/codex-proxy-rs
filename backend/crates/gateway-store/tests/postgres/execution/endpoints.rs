//! 无账号和模型的插件端点仍然保留尝试、交付、计费与客户端 Key

use super::{
    TestDatabase, accepted_request, early_failure, observability_repository, stored_row,
    successful_core_finalization, zero_attempt_range,
};
use crate::postgres::usage_data::{audit_record, totals};
use gateway_admin::model::usage_data::{ProviderScope, UsageCost, UsageCostSource};
use gateway_core::{
    engine::{
        AttemptRecord, AttemptTrigger, ExecutionStore, NewModelRequest, ProviderExecutionIdentity,
    },
    metering::ProviderReportedCost,
    operation::OperationKind,
    routing::{ProviderKind, ProviderOrigin, UpstreamModelId},
    upstream::UpstreamSendState,
};
use std::num::NonZeroU32;

pub(in crate::postgres) fn endpoint_attempt(
    request: &NewModelRequest,
    kind: &str,
) -> AttemptRecord {
    AttemptRecord {
        request_id: request.id.clone(),
        attempt_count: NonZeroU32::MIN,
        trigger: AttemptTrigger::Initial,
        provider_kind: ProviderKind::new(kind).unwrap(),
        provider_origin: ProviderOrigin::Plugin {
            instance_id: uuid::Uuid::now_v7().to_string(),
            plugin_id: "test.provider".into(),
        },
        provider_operation: Some("tasks.create".into()),
        provider_account_ref: None,
        upstream_model_id: None,
        account_snapshot: None,
        reasoning_effort: None,
        upstream_transport: "http_json".into(),
        http_version: None,
        account_selection_wait_ms: None,
        capacity_used_slots: None,
        capacity_total_slots: None,
    }
}

#[tokio::test]
async fn accountless_endpoint_preserves_zero_reported_and_unknown_costs() {
    let Some(db) = TestDatabase::create("endpoint_cost").await else {
        return;
    };
    let store = crate::postgres::execution_store(&db.pool);
    let mut request = accepted_request("req_endpoint");
    request.protocol = "provider-http".into();
    request.operation = OperationKind::ProviderHttp;
    request.endpoint = "/v1/tasks".into();
    request.client_transport = "http_json".into();
    request.requested_model = None;
    let repository = observability_repository(&db.pool);
    for (id, ticks) in [
        ("req_paid", Some(12_500_000_000)),
        ("req_free", Some(0)),
        ("req_unknown", None),
    ] {
        request.id = gateway_core::engine::ModelRequestId::new(id).unwrap();
        let attempt = endpoint_attempt(&request, "p-sample");
        let identity = ProviderExecutionIdentity {
            kind: attempt.provider_kind.clone(),
            origin: attempt.provider_origin.clone(),
            operation: attempt.provider_operation.clone(),
        };
        if ticks == Some(0) {
            store.create_model_request(request.clone()).await.unwrap();
            store.record_attempt(attempt).await.unwrap();
        } else {
            store
                .create_model_request_with_attempt(request.clone(), attempt)
                .await
                .unwrap();
        }
        store
            .mark_send_state(&request.id, UpstreamSendState::Sent)
            .await
            .unwrap();
        let running = stored_row(&db.pool, id).await;
        assert_eq!(running["provider_origin"], "plugin");
        assert_eq!(
            running["provider_instance_id"].as_str(),
            identity.origin.instance_id()
        );
        assert_eq!(running["provider_operation"], "tasks.create");
        let mut result = successful_core_finalization(id);
        result.provider = Some(identity);
        result.provider_metadata_json =
            Some(serde_json::json!({"provider_data":{"duration":8}}).to_string());
        result.upstream_transport = Some("http_json".into());
        result.downstream_committed_at = Some(result.completed_at);
        if let Some(amount) = ticks {
            result.cost = ProviderReportedCost::from_usd_ticks(amount)
                .unwrap()
                .into_estimate();
        }
        store.finalize_model_request(result).await.unwrap();
        let completed = stored_row(&db.pool, id).await;
        assert_eq!(
            completed["provider_observation_json"]["provider_data"]["duration"],
            8
        );
        assert_eq!(
            completed["provider_instance_id"],
            running["provider_instance_id"]
        );
        assert!(matches!(
            repository.usage_record_detail(id).await,
            Err(gateway_store::StoreError::NotFound { .. })
        ));
        let row = audit_record(&db.pool, id).await.data;
        assert_eq!(row.client_key_ref, request.client_api_key_ref.as_str());
        assert_eq!(row.operation, "provider_http");
        assert_eq!(completed["attempt_count"], 1);
        assert_eq!(row.provider.as_deref(), Some("p-sample"));
        assert!(row.requested_model.is_none());
        assert!(row.model.is_none());
        assert!(row.account_ref.is_none());
        if let Some(ticks) = ticks {
            let UsageCost::Known {
                source,
                currency,
                amount,
            } = row.cost
            else {
                panic!("missing reported endpoint cost");
            };
            assert_eq!(source, UsageCostSource::ProviderReported);
            assert_eq!(currency, "USD");
            assert_eq!(
                amount
                    .parse::<gateway_core::metering::Decimal>()
                    .unwrap()
                    .canonical(),
                if ticks == 0 { "0" } else { "1.25" }
            );
        } else {
            assert_eq!(row.cost, UsageCost::Unavailable);
        }
    }
    crate::postgres::drain_analytics(&db.pool).await;
    let projected: i64 = sqlx::query_scalar(
        "select count(*) from request_analytics_facts f join model_requests r using (id)
          where f.provider_origin = 'plugin' and f.provider_operation = 'tasks.create'
            and f.provider_instance_id = r.provider_instance_id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(projected, 3);
    let summary = totals(
        &db.pool,
        zero_attempt_range(&request),
        ProviderScope::Provider("p-sample".into()),
    )
    .await;
    assert_eq!(summary.cost_coverage.provider_reported.get(), 2);
    assert_eq!(summary.costs.len(), 1);
    assert_eq!(summary.costs[0].amount, "1.25");
    db.close().await;
}

#[tokio::test]
async fn only_plugin_native_endpoints_can_send_without_accounts() {
    let Some(db) = TestDatabase::create("endpoint_guard").await else {
        return;
    };
    let store = crate::postgres::execution_store(&db.pool);
    for (kind, operation) in [
        ("openai", OperationKind::ProviderHttp),
        ("p-sample", OperationKind::Generate),
    ] {
        let mut request = accepted_request("req_invalid_endpoint");
        request.operation = operation;
        let mut attempt = endpoint_attempt(&request, kind);
        if kind == "openai" {
            attempt.provider_origin = ProviderOrigin::Builtin;
        }
        assert!(
            store
                .create_model_request_with_attempt(request, attempt)
                .await
                .is_err()
        );
    }
    db.close().await;
}

#[tokio::test]
async fn accountless_endpoint_with_a_model_keeps_both_model_identifiers() {
    let Some(db) = TestDatabase::create("endpoint_model").await else {
        return;
    };
    let store = crate::postgres::execution_store(&db.pool);
    let id = "req_endpoint_model";
    let mut request = accepted_request(id);
    request.operation = OperationKind::ProviderHttp;
    request.protocol = "provider-http".into();
    let mut attempt = endpoint_attempt(&request, "p-sample");
    attempt.upstream_model_id = Some(UpstreamModelId::new("upstream").unwrap());
    store
        .create_model_request_with_attempt(request, attempt)
        .await
        .unwrap();
    let mut result = successful_core_finalization(id);
    result.upstream_transport = Some("http_json".into());
    result.downstream_committed_at = Some(result.completed_at);
    store.finalize_model_request(result).await.unwrap();
    let row = audit_record(&db.pool, id).await.data;
    assert_eq!(row.requested_model.as_deref(), Some("coding"));
    assert_eq!(row.model.as_deref(), Some("upstream"));
    assert!(row.account_ref.is_none());
    db.close().await;
}

#[tokio::test]
async fn preparation_failure_preserves_the_selected_endpoint_without_an_attempt() {
    let Some(db) = TestDatabase::create("endpoint_preparation").await else {
        return;
    };
    let store = crate::postgres::execution_store(&db.pool);
    let id = "req_preparation";
    let mut request = accepted_request(id);
    request.operation = OperationKind::ProviderHttp;
    request.requested_model = None;
    request.protocol = "provider-http".into();
    request.endpoint = "/v1/tasks".into();
    let mut result = early_failure(&request);
    result.diagnostic_trace_json = None;
    let instance = uuid::Uuid::now_v7().to_string();
    result.provider = Some(ProviderExecutionIdentity {
        kind: ProviderKind::new("p-sample").unwrap(),
        origin: ProviderOrigin::Plugin {
            instance_id: instance.clone(),
            plugin_id: "test.provider".into(),
        },
        operation: Some("tasks.create".into()),
    });
    store.create_model_request(request).await.unwrap();
    store.finalize_model_request(result).await.unwrap();
    let row = stored_row(&db.pool, id).await;
    assert_eq!(row["provider_kind"], "p-sample");
    assert_eq!(row["provider_origin"], "plugin");
    assert_eq!(row["provider_instance_id"], instance);
    assert_eq!(row["provider_operation"], "tasks.create");
    assert_eq!(row["attempt_count"], 0);
    assert_eq!(row["upstream_send_state"], "not_sent");
    assert!(row["provider_account_ref"].is_null());
    assert!(row["upstream_transport"].is_null());
    db.close().await;
}
