//! 验证执行错误到 OpenAI 状态码、错误正文与重试提示的映射

use axum::{body::to_bytes, http::StatusCode};
use gateway_core::engine::EngineError;
use gateway_core::error::{
    ClientVisibleUpstreamError, GatewayError, GatewayErrorKind, ProviderError, ProviderErrorKind,
    StoreError, StoreErrorKind,
};
use gateway_core::upstream::UpstreamSendState;

use gateway_api::data_plane::error::{
    engine_error_response, gateway_error_contract, gateway_error_from_engine,
    gateway_error_response, openai_error_response,
};

#[tokio::test]
async fn configuration_rejection_matches_the_initial_authentication_response() {
    let (status, axum::Json(expected)) =
        gateway_api::data_plane::error::runtime_unavailable_response();
    let response = gateway_error_response(&GatewayError::runtime_configuration_unavailable());
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let actual: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(actual["error"]["code"], "runtime_configuration_unavailable");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn ordinary_upstream_rejections_preserve_status_body_and_client_retry_advice() {
    use bytes::Bytes;
    use gateway_core::error::ClientVisibleUpstreamResponse;
    use gateway_core::event::ProviderResponseHeader;

    let body = Bytes::from_static(br#"{ "error":{"code":"Vendor.Future.v2","type":"server_error","message":"original failure","future":9007199254740993} }"#);
    for status in [400, 409, 500, 503, 504] {
        let error = EngineError::Provider(
            ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::NotSent)
                .with_retry_prohibited()
                .with_client_visible_upstream_response(
                    ClientVisibleUpstreamResponse::new(
                        status,
                        Some(b"application/problem+json".to_vec()),
                        body.clone(),
                    )
                    .with_headers(vec![
                        ProviderResponseHeader::new("retry-after", Bytes::from_static(b"17")),
                        ProviderResponseHeader::new(
                            "X-Models-ETag",
                            Bytes::from_static(b"catalog"),
                        ),
                        ProviderResponseHeader::new("x-model-etag", Bytes::from_static(b"row")),
                        ProviderResponseHeader::new(
                            "openai-project",
                            Bytes::from_static(b"private"),
                        ),
                    ]),
                ),
        );
        let response = engine_error_response(&error);
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
        assert_eq!(response.headers()["retry-after"], "17");
        assert_eq!(response.headers()["x-models-etag"], "catalog");
        assert_eq!(response.headers()["x-model-etag"], "row");
        assert!(!response.headers().contains_key("openai-project"));
        assert_eq!(to_bytes(response.into_body(), 4096).await.unwrap(), body);
    }
}

#[tokio::test]
async fn capacity_errors_offer_client_retry_without_changing_upstream_facts() {
    use bytes::Bytes;
    use gateway_core::error::ClientVisibleUpstreamResponse;
    use gateway_core::event::ProviderResponseHeader;
    use gateway_core::upstream::OpaqueUpstreamValue;
    use serde_json::{Value, json};

    for code in ["server_is_overloaded", "slow_down"] {
        for status in [400, 429, 503] {
            for raw_response in [false, true] {
                let original = json!({"error": {
                    "code": code, "type": "service_unavailable_error", "message": "busy",
                    "param": "model", "future": {"keep": true},
                    "headers": {"Retry-After":"309", "retry-after-ms":"309000", "x-request-id":"req_capacity"}
                }});
                let mut provider = ProviderError::new(
                    ProviderErrorKind::UpstreamCapacityUnavailable,
                    UpstreamSendState::Sent,
                )
                .with_status(status)
                .with_upstream_code(OpaqueUpstreamValue::new(code.to_owned()))
                .with_client_visible_upstream_error(
                    ClientVisibleUpstreamError::new(
                        "busy",
                        Some(code.to_owned()),
                        Some("service_unavailable_error".to_owned()),
                    ),
                );
                if raw_response {
                    provider = provider.with_client_visible_upstream_response(
                        ClientVisibleUpstreamResponse::new(
                            status,
                            Some(b"application/json".to_vec()),
                            Bytes::from(original.to_string()),
                        )
                        .with_headers(vec![
                            ProviderResponseHeader::new(
                                "x-request-id",
                                Bytes::from_static(b"req_capacity"),
                            ),
                            ProviderResponseHeader::new("retry-after", Bytes::from_static(b"7")),
                            ProviderResponseHeader::new(
                                "retry-after-ms",
                                Bytes::from_static(b"7000"),
                            ),
                        ]),
                    );
                }
                let error = EngineError::Provider(provider);
                let response = engine_error_response(&error);
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                if raw_response {
                    assert_eq!(response.headers()["x-request-id"], "req_capacity");
                    assert_eq!(response.headers()["retry-after"], "7");
                    assert_eq!(response.headers()["retry-after-ms"], "7000");
                }
                let body: Value = serde_json::from_slice(
                    &to_bytes(response.into_body(), 4096)
                        .await
                        .expect("response body"),
                )
                .expect("JSON");
                assert_eq!(body["error"]["code"], "server_error");
                assert_eq!(body["error"]["message"], "busy");
                assert_eq!(body["error"]["type"], "service_unavailable_error");
                if raw_response {
                    let mut expected = original.clone();
                    expected["error"]["code"] = json!("server_error");
                    assert_eq!(body, expected);
                }
                let EngineError::Provider(provider) = error else {
                    unreachable!()
                };
                assert_eq!(provider.upstream_status(), Some(status));
                assert_eq!(
                    provider.upstream_code().map(OpaqueUpstreamValue::as_str),
                    Some(code)
                );
                assert_eq!(
                    provider
                        .client_visible_upstream_error()
                        .expect("detail")
                        .code(),
                    Some(code)
                );
                if let Some(raw) = provider.client_visible_upstream_response() {
                    assert_eq!(
                        serde_json::from_slice::<Value>(raw.body()).expect("original JSON"),
                        original
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn capacity_client_replay_preserves_recovery_status_and_failure_correlation() {
    use bytes::Bytes;
    use gateway_core::error::ClientVisibleUpstreamResponse;
    use gateway_core::upstream::OpaqueUpstreamValue;
    use std::time::Duration;

    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::UpstreamCapacityUnavailable,
            UpstreamSendState::Sent,
        )
        .with_retry_after(Duration::from_secs(309))
        .with_upstream_request_id(OpaqueUpstreamValue::new("req_original_capacity"))
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "Resend full history.",
            Some("previous_response_not_found".to_owned()),
            Some("invalid_request_error".to_owned()),
        ))
        .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            400,
            Some(b"application/json".to_vec()),
            Bytes::from_static(br#"{"error":{"code":"previous_response_not_found"}}"#),
        )),
    );
    let response = engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()["x-request-id"], "req_original_capacity");
    assert!(!response.headers().contains_key("retry-after"));
    assert!(!response.headers().contains_key("retry-after-ms"));
}

#[tokio::test]
async fn classified_capacity_error_without_special_code_returns_retryable_http_status() {
    use bytes::Bytes;
    use gateway_core::error::ClientVisibleUpstreamResponse;

    let body = Bytes::from_static(br#"{"error":{"code":null,"type":"server_error","message":"Selected model is at capacity. Please try a different model."}}"#);
    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::UpstreamCapacityUnavailable,
            UpstreamSendState::Sent,
        )
        .with_status(400)
        .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            400,
            Some(b"application/json".to_vec()),
            body.clone(),
        )),
    );
    let response = engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        to_bytes(response.into_body(), 4096).await.expect("body"),
        body
    );
}

#[tokio::test]
async fn key_budget_errors_use_the_official_quota_type_and_preserve_limit_details() {
    for code in ["key_daily_budget_exceeded", "key_weekly_budget_exceeded"] {
        let error = GatewayError::new(GatewayErrorKind::BudgetExhausted, "key budget exhausted")
            .with_client_code(code)
            .with_retry_after(std::time::Duration::from_millis(1501));
        let response = gateway_error_response(&error);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "2");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["error"]["type"], "usage_limit_reached");
    }
}

#[test]
fn invalid_request_error_should_map_to_openai_bad_request() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::InvalidRequest),
        (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request",
        )
    );
}

#[test]
fn unsupported_error_should_map_to_openai_bad_request() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::Unsupported),
        (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "unsupported_capability",
        )
    );
}

#[test]
fn model_not_found_error_should_map_to_openai_model_not_found() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::ModelNotFound),
        (
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_found",
        )
    );
}

#[test]
fn no_available_provider_error_should_map_to_service_unavailable() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::NoAvailableProvider),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "no_available_provider",
        )
    );
}

#[test]
fn account_capacity_error_should_map_to_service_unavailable() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::AccountCapacityUnavailable),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "account_capacity_unavailable",
        )
    );
}

#[test]
fn provider_infrastructure_error_should_map_to_service_unavailable() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::ProviderInfrastructureUnavailable),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "provider_infrastructure_unavailable",
        )
    );
}

#[test]
fn rate_limited_error_should_map_to_openai_retryable_status() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::RateLimited),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
        )
    );
}

#[test]
fn middleware_capacity_is_service_unavailable() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::MiddlewareCapacityUnavailable),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "middleware_capacity_unavailable"
        ),
    );
}

#[test]
fn queue_rejections_keep_distinct_retryable_http_codes() {
    for (kind, code) in [
        (
            GatewayErrorKind::ConcurrencyQueueFull,
            "concurrency_queue_full",
        ),
        (
            GatewayErrorKind::ConcurrencyQueueTimeout,
            "concurrency_queue_timeout",
        ),
    ] {
        assert_eq!(
            gateway_error_contract(kind),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", code),
        );
    }
}

#[test]
fn upstream_unavailable_error_should_map_to_bad_gateway() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::UpstreamUnavailable),
        (
            StatusCode::BAD_GATEWAY,
            "server_error",
            "upstream_unavailable",
        )
    );
}

#[test]
fn timeout_error_should_map_to_gateway_timeout() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::Timeout),
        (
            StatusCode::GATEWAY_TIMEOUT,
            "server_error",
            "request_timeout",
        )
    );
}

#[test]
fn cancelled_error_should_not_be_misclassified_as_upstream_failure() {
    assert_eq!(
        gateway_error_contract(GatewayErrorKind::Cancelled),
        (
            StatusCode::REQUEST_TIMEOUT,
            "server_error",
            "request_cancelled",
        )
    );
}

#[test]
fn engine_provider_error_should_preserve_retry_classification() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::RateLimited,
        UpstreamSendState::Sent,
    ));

    assert_eq!(
        gateway_error_from_engine(&error).kind(),
        GatewayErrorKind::RateLimited
    );
}

#[test]
fn local_provider_capacity_exhaustion_should_map_to_service_unavailable() {
    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::AccountCapacityUnavailable,
            UpstreamSendState::NotSent,
        )
        .with_retry_after(std::time::Duration::from_millis(7100)),
    );
    assert_eq!(engine_error_response(&error).headers()["retry-after"], "8");

    let projected = gateway_error_from_engine(&error);
    assert_eq!(
        projected.kind(),
        GatewayErrorKind::AccountCapacityUnavailable
    );
    assert_eq!(
        projected.safe_message(),
        "No eligible account currently has capacity for this request."
    );
}

#[tokio::test]
async fn no_eligible_provider_account_should_preserve_safe_provider_detail() {
    let detail = ClientVisibleUpstreamError::new(
        "This request requires an upstream WebSocket.",
        Some("websocket_account_unavailable".to_owned()),
        None,
    );
    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        )
        .with_client_visible_upstream_error(detail),
    );
    let gateway = gateway_error_from_engine(&error);

    assert_eq!(gateway.kind(), GatewayErrorKind::NoAvailableProvider);
    assert_eq!(
        gateway.client_message(),
        "This request requires an upstream WebSocket."
    );
    assert_eq!(
        gateway.client_error_code(),
        Some("websocket_account_unavailable")
    );
    assert_eq!(gateway.client_error_type(), None);
    assert_eq!(
        gateway.safe_message(),
        "The gateway found no eligible account for this request."
    );
    let response = engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(body["error"]["type"], "server_error");
    assert_eq!(body["error"]["code"], "websocket_account_unavailable");
    assert_eq!(body["error"]["message"], gateway.client_message());
}

#[test]
fn provider_infrastructure_failure_should_have_a_distinct_client_contract() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::ProviderInfrastructureUnavailable,
        UpstreamSendState::NotSent,
    ));

    let projected = gateway_error_from_engine(&error);
    assert_eq!(
        projected.kind(),
        GatewayErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        projected.safe_message(),
        "Gateway account selection is temporarily unavailable."
    );
}

#[test]
fn no_eligible_provider_account_should_map_to_service_unavailable() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::NoEligibleAccount,
        UpstreamSendState::NotSent,
    ));

    let projected = gateway_error_from_engine(&error);
    assert_eq!(projected.kind(), GatewayErrorKind::NoAvailableProvider);
    assert_eq!(
        projected.safe_message(),
        "The gateway found no eligible account for this request."
    );
}

#[test]
fn provider_unavailability_should_remain_bad_gateway_regardless_of_send_state() {
    for send_state in [UpstreamSendState::NotSent, UpstreamSendState::Sent] {
        let error = EngineError::Provider(ProviderError::new(
            ProviderErrorKind::Unavailable,
            send_state,
        ));

        assert_eq!(
            gateway_error_from_engine(&error).kind(),
            GatewayErrorKind::UpstreamUnavailable
        );
    }
}

#[test]
fn engine_provider_invalid_request_should_remain_a_client_request_error() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::InvalidRequest,
        UpstreamSendState::Sent,
    ));

    assert_eq!(
        gateway_error_from_engine(&error).kind(),
        GatewayErrorKind::InvalidRequest
    );
}

#[test]
fn engine_provider_unsupported_capability_should_remain_unsupported() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::Unsupported,
        UpstreamSendState::NotSent,
    ));

    assert_eq!(
        gateway_error_from_engine(&error).kind(),
        GatewayErrorKind::Unsupported
    );
}

#[test]
fn engine_provider_credential_failures_should_not_impersonate_client_auth_failures() {
    let mut messages = std::collections::HashSet::new();
    for kind in [
        ProviderErrorKind::Unauthorized,
        ProviderErrorKind::PermissionDenied,
    ] {
        let error = EngineError::Provider(ProviderError::new(kind, UpstreamSendState::Sent));
        let mapped = gateway_error_from_engine(&error);

        assert_eq!(mapped.kind(), GatewayErrorKind::UpstreamUnavailable);
        assert!(
            mapped
                .safe_message()
                .to_lowercase()
                .contains("upstream account")
        );
        messages.insert(mapped.safe_message().to_owned());
    }
    assert_eq!(
        messages.len(),
        2,
        "authentication and permission failures must be distinguishable"
    );
}

#[test]
fn provider_quota_exhaustion_preserves_its_kind_and_retryable_fallback() {
    let error = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::QuotaExhausted,
        UpstreamSendState::Sent,
    ));

    let kind = gateway_error_from_engine(&error).kind();
    assert_eq!(kind.as_str(), "quota_exhausted");
    assert_eq!(
        gateway_error_contract(kind),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded"
        ),
    );
}

#[tokio::test]
async fn locally_exhausted_account_pool_returns_official_usage_limit_contract() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let now = SystemTime::now();
    let future = now + Duration::from_secs(3600);
    for reset in [None, Some(now - Duration::from_secs(1)), Some(future)] {
        let mut provider = ProviderError::new(
            ProviderErrorKind::AccountPoolQuotaExhausted,
            UpstreamSendState::NotSent,
        );
        if let Some(at) = reset {
            provider = provider.with_quota_reset_at(at);
        }
        let response = engine_error_response(&EngineError::Provider(provider));
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let mut expected = serde_json::json!({
            "message": "The usage limit has been reached.",
            "type": "usage_limit_reached",
            "code": "usage_limit_reached"
        });
        if reset == Some(future) {
            let seconds: u64 = response.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            let remaining = future
                .duration_since(SystemTime::now())
                .unwrap()
                .as_secs_f64()
                .ceil() as u64;
            assert!((remaining..=3600).contains(&seconds));
            expected["resets_at"] = future.duration_since(UNIX_EPOCH).unwrap().as_secs().into();
            expected["resets_in_seconds"] = seconds.into();
        } else {
            assert!(!response.headers().contains_key("retry-after"));
        }
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["error"], expected);
    }
}

#[test]
fn engine_provider_timeout_and_cancellation_should_remain_distinct() {
    let timeout = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::Timeout,
        UpstreamSendState::Ambiguous,
    ));
    let cancelled = EngineError::Provider(ProviderError::new(
        ProviderErrorKind::Cancelled,
        UpstreamSendState::Sent,
    ));

    assert_eq!(
        (
            gateway_error_from_engine(&timeout).kind(),
            gateway_error_from_engine(&cancelled).kind(),
        ),
        (GatewayErrorKind::Timeout, GatewayErrorKind::Cancelled)
    );
}

#[test]
fn engine_provider_runtime_failures_preserve_the_cause_without_exposing_internal_details() {
    let mut messages = std::collections::HashSet::new();
    for kind in [
        ProviderErrorKind::Transport,
        ProviderErrorKind::Protocol,
        ProviderErrorKind::Unavailable,
        ProviderErrorKind::ProcessTerminated,
    ] {
        let error = EngineError::Provider(
            ProviderError::new(kind, UpstreamSendState::Ambiguous)
                .with_source(std::io::Error::other("PRIVATE_ENDPOINT_AND_CREDENTIAL")),
        );

        let projected = gateway_error_from_engine(&error);
        assert_eq!(projected.kind(), GatewayErrorKind::UpstreamUnavailable);
        assert!(!projected.client_message().contains("PRIVATE_"));
        messages.insert(projected.client_message().to_owned());
    }
    assert_eq!(
        messages.len(),
        4,
        "different failure causes must remain distinguishable"
    );
}

#[test]
fn engine_store_error_should_collapse_to_safe_internal_error() {
    let error = EngineError::Store(StoreError::new(StoreErrorKind::Unavailable));

    let projected = gateway_error_from_engine(&error);
    assert_eq!(projected.kind(), GatewayErrorKind::Internal);
    assert_eq!(projected.safe_message(), "Request execution failed.");
}
#[test]
fn openai_error_response_should_preserve_only_safe_contract_fields() {
    let (status, body) = openai_error_response(
        StatusCode::BAD_GATEWAY,
        "Upstream service is unavailable.",
        "server_error",
        "upstream_unavailable",
    );

    assert_eq!(
        (status, body.0),
        (
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "error": {
                    "message": "Upstream service is unavailable.",
                    "type": "server_error",
                    "code": "upstream_unavailable"
                }
            }),
        )
    );
}

#[tokio::test]
async fn gateway_error_response_should_expose_only_structured_client_visible_upstream_fields() {
    let error = GatewayError::from_provider(
        &ProviderError::new(ProviderErrorKind::QuotaExhausted, UpstreamSendState::Sent)
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                "Your Codex quota is exhausted",
                Some("quota_exhausted".to_owned()),
                Some("rate_limit_error".to_owned()),
            )),
    );

    let response = gateway_error_response(&error);
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read OpenAI error body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("OpenAI error JSON");

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body,
        serde_json::json!({
            "error": {
                "message": "Your Codex quota is exhausted",
                "type": "rate_limit_error",
                "code": "quota_exhausted"
            }
        })
    );
}

#[tokio::test]
async fn upstream_message_too_big_returns_actionable_http_error() {
    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::MessageTooBig,
            UpstreamSendState::Ambiguous,
        )
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "message too big",
            Some("message_too_big".to_owned()),
            Some("invalid_request_error".to_owned()),
        )),
    );

    let response = engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("read message-too-big response");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("OpenAI error JSON");
    assert_eq!(
        body["error"],
        serde_json::json!({
            "message": "message too big",
            "type": "invalid_request_error",
            "code": "message_too_big",
        })
    );
}

#[tokio::test]
async fn session_policy_rejection_returns_bad_request_with_the_policy_code() {
    let error = EngineError::Provider(
        ProviderError::new(
            ProviderErrorKind::SessionPolicyRestricted,
            UpstreamSendState::NotSent,
        )
        .with_retry_prohibited()
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "No account is available for this session after a policy rejection.",
            Some("cyber_policy".to_owned()),
            Some("invalid_request_error".to_owned()),
        )),
    );
    let response = engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "cyber_policy");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(
        body["error"]["message"],
        "No account is available for this session after a policy rejection."
    );
}

#[tokio::test]
async fn continuation_recovery_should_preserve_the_official_retry_signal() {
    let error = GatewayError::from_provider(&ProviderError::responses_replay_required(
        "scope_unavailable",
        UpstreamSendState::NotSent,
    ));

    let response = gateway_error_response(&error);
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read continuation recovery response");
    let body: serde_json::Value =
        serde_json::from_slice(&body).expect("continuation recovery JSON");

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        serde_json::json!({
            "error": {
                "message": "Previous response was not found. Retrying the full request.",
                "type": "invalid_request_error",
                "code": "previous_response_not_found"
            }
        })
    );
}

mod model_routing {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use gateway_core::engine::execution::DefaultExecutionService;
    use gateway_core::engine::provider::ProviderRegistry;
    use gateway_core::routing::RuntimeSnapshot;
    use gateway_core::runtime::RuntimeSnapshotHandle;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::data_plane::{
        IgnoredClientApiKeyUsage, UnusedAdmissions, UnusedContinuation, UnusedExecutionStore,
    };

    async fn request_model(
        snapshot: RuntimeSnapshot,
        model: &str,
        stream: bool,
    ) -> (StatusCode, Value) {
        let execution = DefaultExecutionService::new(
            RuntimeSnapshotHandle::new(snapshot),
            Arc::new(UnusedExecutionStore),
            ProviderRegistry::default(),
            Arc::new(UnusedAdmissions),
            Arc::new(UnusedContinuation),
            Arc::new(IgnoredClientApiKeyUsage),
            Arc::new(crate::support::RecordingDiagnostics::default()),
        );
        let response = crate::data_plane::api_router(Arc::new(execution))
            .await
            .oneshot(
                Request::post("/v1/responses")
                    .header("authorization", "Bearer sk_model_routing")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model": model, "input": "hello", "stream": stream}).to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), 16 * 1024)
            .await
            .expect("error body");
        (status, serde_json::from_slice(&body).expect("error JSON"))
    }

    #[tokio::test]
    async fn missing_models_should_return_404_with_a_specific_explanation() {
        for (model, mappings, message) in [
            (
                "missing-model",
                BTreeMap::new(),
                "Model unavailable for this API key. Check the model name.",
            ),
            (
                "model-a",
                BTreeMap::from([("model-a".to_owned(), "missing-target".to_owned())]),
                "Mapped model unavailable for this API key. Check the model mapping.",
            ),
        ] {
            for stream in [false, true] {
                let snapshot = crate::data_plane::snapshot("sk_model_routing", "openai");
                let settings = snapshot
                    .settings()
                    .clone()
                    .with_model_mappings(mappings.clone());
                let snapshot = snapshot.with_settings(&settings).unwrap();
                let response = request_model(snapshot, model, stream).await;

                assert_eq!(
                    response,
                    (
                        StatusCode::NOT_FOUND,
                        json!({"error": {
                            "type": "invalid_request_error",
                            "code": "model_not_found",
                            "message": message,
                        }}),
                    ),
                    "model={model}, stream={stream}",
                );
            }
        }
    }
}

#[tokio::test]
async fn quota_recovery_http_response_uses_projection_without_replacing_upstream_facts() {
    use bytes::Bytes;
    use gateway_core::error::{ClientVisibleUpstreamResponse, OpaqueUpstreamValue};
    let body = Bytes::from_static(br#"{"error":{"code":"previous_response_not_found","type":"invalid_request_error","message":"Previous response was not found. Retrying the full request."}}"#);
    let provider = ProviderError::new(ProviderErrorKind::QuotaExhausted, UpstreamSendState::Sent)
        .with_status(429)
        .with_upstream_code(OpaqueUpstreamValue::new("usage_limit_reached"))
        .with_retry_after(std::time::Duration::from_secs(129_600))
        .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            400,
            Some(b"application/json".to_vec()),
            body.clone(),
        ));
    let error = EngineError::Provider(provider);
    let response = gateway_api::data_plane::error::engine_error_response(&error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert!(!response.headers().contains_key("retry-after"));
    assert_eq!(to_bytes(response.into_body(), 4096).await.unwrap(), body);
    let EngineError::Provider(provider) = error else {
        unreachable!()
    };
    assert_eq!(provider.upstream_status(), Some(429));
    assert_eq!(
        provider.upstream_code().unwrap().as_str(),
        "usage_limit_reached"
    );
}

#[test]
fn final_connection_failures_and_local_capacity_have_distinct_http_statuses() {
    for (kind, expected) in [
        (ProviderErrorKind::Transport, StatusCode::BAD_GATEWAY),
        (ProviderErrorKind::Timeout, StatusCode::GATEWAY_TIMEOUT),
        (
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let error = EngineError::Provider(ProviderError::new(kind, UpstreamSendState::NotSent));
        assert_eq!(engine_error_response(&error).status(), expected);
    }
    for kind in [
        GatewayErrorKind::NoAvailableProvider,
        GatewayErrorKind::AccountCapacityUnavailable,
    ] {
        assert_eq!(
            gateway_error_response(&GatewayError::new(kind, "temporarily unavailable")).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

#[tokio::test]
async fn local_request_details_survive_execution_without_exposing_the_diagnostic_source() {
    for with_details in [false, true] {
        let mut provider =
            ProviderError::invalid_request("The parameter is not supported by this upstream.")
                .with_source(std::io::Error::other("PRIVATE_REQUEST_CONTENT"));
        if with_details {
            provider = provider
                .with_request_details("unsupported_parameter", Some("tools[0].custom.format"));
        }
        let error = EngineError::Provider(provider.stable_snapshot());
        let response = engine_error_response(&error);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        if with_details {
            assert_eq!(body["error"]["code"], "unsupported_parameter");
            assert_eq!(body["error"]["param"], "tools[0].custom.format");
        } else {
            assert_eq!(body["error"]["code"], "invalid_request");
            assert!(body["error"].get("param").is_none());
        }
        assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE_REQUEST_CONTENT"));
    }
}
