//! 无账号和模型的插件端点仍然保留尝试、交付、计费与客户端 Key

use super::{
    TestDatabase, accepted_request, observability_repository, successful_core_finalization,
    zero_attempt_range,
};
use gateway_core::{
    engine::{AttemptRecord, AttemptTrigger, ExecutionStore, NewModelRequest},
    metering::ProviderReportedCost,
    operation::OperationKind,
    routing::{ProviderKind, UpstreamModelId},
    upstream::UpstreamSendState,
};
use gateway_store::postgres::UsageRecordFilter;
use std::num::NonZeroU32;

fn endpoint_attempt(request: &NewModelRequest, kind: &str) -> AttemptRecord {
    AttemptRecord {
        request_id: request.id.clone(),
        attempt_count: NonZeroU32::MIN,
        trigger: AttemptTrigger::Initial,
        provider_kind: ProviderKind::new(kind).unwrap(),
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
        let mut result = successful_core_finalization(id);
        result.upstream_transport = Some("http_json".into());
        result.downstream_committed_at = Some(result.completed_at);
        if let Some(amount) = ticks {
            result.cost = ProviderReportedCost::from_usd_ticks(amount)
                .unwrap()
                .into_estimate();
        }
        store.finalize_model_request(result).await.unwrap();
        let detail = repository.usage_record_detail(id).await.unwrap();
        let row = detail.request;
        assert_eq!(row.client_api_key_ref, request.client_api_key_ref.as_str());
        assert_eq!(row.operation, "provider_http");
        assert_eq!(row.attempt_count, 1);
        assert_eq!(row.provider_kind.as_deref(), Some("p-sample"));
        assert!(row.requested_model_id.is_none());
        assert!(row.upstream_model_id.is_none());
        assert!(row.provider_account_ref.is_none());
        if let Some(amount) = ticks {
            assert_eq!(row.cost_source, "provider_reported");
            assert_eq!(row.cost_currency.as_deref(), Some("USD"));
            assert_eq!(
                row.cost_amount.unwrap().as_str(),
                if amount == 0 { "0" } else { "1.25" }
            );
        } else {
            assert_eq!(row.cost_source, "unavailable");
            assert!(row.cost_amount.is_none());
            assert!(row.cost_currency.is_none());
        }
    }
    crate::postgres::drain_analytics(&db.pool).await;
    let summary = repository
        .usage_summary(
            zero_attempt_range(&request),
            UsageRecordFilter {
                client_api_key_ref: Some(request.client_api_key_ref.as_str().into()),
                provider_kind: Some("p-sample".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(summary.attempts.cost_coverage.provider_reported_count, 2);
    assert_eq!(summary.attempts.costs.len(), 1);
    assert_eq!(summary.attempts.costs[0].amount.as_str(), "1.25");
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
        let attempt = endpoint_attempt(&request, kind);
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
    let row = observability_repository(&db.pool)
        .usage_record_detail(id)
        .await
        .unwrap()
        .request;
    assert_eq!(row.requested_model_id.as_deref(), Some("coding"));
    assert_eq!(row.upstream_model_id.as_deref(), Some("upstream"));
    assert!(row.provider_account_ref.is_none());
    db.close().await;
}
