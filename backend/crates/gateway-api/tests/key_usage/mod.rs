//! 通过真实路由验证会话隔离、范围收敛和对外字段白名单

use std::sync::atomic::Ordering;

use axum::{
    Router,
    http::{Method, StatusCode, header},
    response::Response,
};
use chrono::Utc;
use gateway_admin::model::observability::{RequestMetrics, RequestOutcome, UsageRecordStatus};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::support::{RAW_KEY, cookie_request, empty_request, json_request, response_json};

mod fixtures;

const RANGE: &str = "startTime=2026-09-01T00:00:00Z&endTime=2026-09-02T00:00:00Z";

async fn login(app: &Router, mode: &str) -> String {
    let body = if mode == "key" {
        json!({"mode": "key", "apiKey": RAW_KEY})
    } else {
        json!({"mode": "admin", "username": "admin_1", "password": "strong-admin-password"})
    };
    let response = app
        .clone()
        .oneshot(json_request(Method::POST, "/api/auth/login", body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn get(app: &Router, resource: &str, suffix: &str, cookie: &str) -> Response {
    let path = if matches!(resource, "config" | "version") {
        format!("/api/key-usage/{resource}{suffix}")
    } else {
        format!("/api/key-usage/{resource}?{RANGE}{suffix}")
    };
    let response = app
        .clone()
        .oneshot(cookie_request(Method::GET, &path, cookie))
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    response
}

#[tokio::test]
async fn version_exposes_only_build_identifiers_for_key_sessions() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    let response = get(&app, "version", "", &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await,
        json!({"version": "3.7.0", "gitSha": "internal-revision"})
    );
    assert_eq!(
        get(&app, "version", "?keyId=other", &cookie).await.status(),
        StatusCode::BAD_REQUEST
    );
    let response = app
        .clone()
        .oneshot(cookie_request(
            Method::GET,
            "/api/admin/system/version",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn config_reveals_only_the_session_keys_name_and_plaintext() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    let response = get(&app, "config", "", &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let data = response_json(response).await;
    assert_eq!(
        data,
        json!({
            "name": "Development",
            "plaintextKey": format!("sk_{}", "a".repeat(43)),
        })
    );
    let overview = get(&app, "overview", "", &cookie).await;
    assert!(
        !response_json(overview)
            .await
            .to_string()
            .contains("plaintextKey")
    );
}

#[tokio::test]
async fn config_rejects_caller_selected_scope() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    for query in [
        "?keyId=other",
        "?id=other",
        "?clientApiKeyRef=other",
        "?provider=openai",
    ] {
        let response = get(&app, "config", query, &cookie).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response_json(response).await["type"],
            "/problems/common/invalid-query"
        );
    }
}

#[tokio::test]
async fn config_does_not_reveal_disabled_or_other_keys() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    {
        let mut key = fixture.client_key.lock().unwrap();
        key.as_mut().unwrap().enabled = false;
    }
    assert_eq!(
        get(&app, "config", "", &cookie).await.status(),
        StatusCode::UNAUTHORIZED
    );
    {
        let mut key = fixture.client_key.lock().unwrap();
        let key = key.as_mut().unwrap();
        key.enabled = true;
        key.id = gateway_core::policy::ClientApiKeyId::new("other-key").unwrap();
    }
    assert_eq!(
        get(&app, "config", "", &cookie).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

fn assert_fields(value: &Value, expected: &[&str]) {
    let mut actual: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn overview_scopes_every_query_and_projects_only_key_visible_fields() {
    let fixture = fixtures::fixture().await;
    fixture.observations.lock().unwrap().trend.as_mut().unwrap()[0].bucket_start =
        "2026-09-01T04:30:00Z".parse().unwrap();
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    let response = get(&app, "overview", "&model=%20coding%20", &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let data = response_json(response).await;
    assert_fields(
        &data,
        &[
            "asOf",
            "asOfDisplay",
            "startTime",
            "endTime",
            "key",
            "summary",
            "trend",
            "healthTimeline",
            "analytics",
        ],
    );
    let (daily, weekly) = {
        let key = fixture.client_key.lock().unwrap();
        let budget = &key.as_ref().unwrap().budget;
        (
            chrono::DateTime::<Utc>::from(budget.daily_window.unwrap().end),
            chrono::DateTime::<Utc>::from(budget.weekly_window.unwrap().end),
        )
    };
    let timezone = fixture.services.timezone();
    assert_eq!(
        data["key"],
        json!({
            "name": "Development",
            "prefix": "cpr_live",
            "maxConcurrency": 0,
            "requestsPerMinute": 0,
            "dailyLimitUsd": "1",
            "weeklyLimitUsd": "5",
            "dailyUsedUsd": "0.640001",
            "weeklyUsedUsd": "2.35",
            "dailyResetsAt": daily,
            "dailyResetsAtDisplay": timezone.local(daily).format("%Y-%m-%d %H:%M:%S").to_string(),
            "weeklyResetsAt": weekly,
            "weeklyResetsAtDisplay": timezone.local(weekly).format("%Y-%m-%d %H:%M:%S").to_string(),
        })
    );
    assert_eq!(data["summary"]["totalTokens"], 1100);
    assert_eq!(data["summary"]["reasoningOutputTokens"], 40);
    assert_eq!(data["trend"][0]["reasoningOutputTokens"], 40);
    assert_eq!(data["summary"]["costUsd"], "0.123456");
    assert_eq!(data["summary"]["costIncomplete"], true);
    assert_eq!(data["trend"][0]["bucketSeconds"], 900);
    assert_eq!(data["trend"][0]["time"], "2026-09-01T04:30:00Z");
    assert_eq!(data["trend"][0]["label"], "09-01 12:30");
    assert_eq!(
        data["healthTimeline"]["points"].as_array().unwrap().len(),
        96
    );
    assert!(!data.to_string().contains("private-sentinel"));
    let observations = fixture.observations.lock().unwrap();
    assert_eq!(observations.summaries.len(), 1);
    assert_eq!(observations.concurrency_selections, vec![false]);
    assert_eq!(observations.trends.len(), 2);
    for (_, filter) in observations
        .summaries
        .iter()
        .chain(observations.trends.iter())
    {
        assert_eq!(filter.client_api_key_ref.as_deref(), Some("key-42"));
        assert!(filter.provider_account_ref.is_none());
        assert!(filter.provider_kind.is_none());
    }
    assert_eq!(
        observations.summaries[0].1.model_contains.as_deref(),
        Some("coding")
    );
    let health = observations
        .trends
        .iter()
        .find(|(_, filter)| filter.model_contains.is_none())
        .unwrap();
    assert_eq!(
        health.0.start,
        gateway_core::time::DeploymentTimeZone::default()
            .day_start(health.0.end)
            .unwrap()
    );
    assert_eq!(
        health.0.end,
        data["asOf"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap()
    );
}

#[tokio::test]
async fn records_keep_pagination_and_hide_admin_and_upstream_data() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    for (kind, outcome) in [
        ("success", RequestOutcome::Succeeded),
        ("error", RequestOutcome::Failed),
        ("all", RequestOutcome::Incomplete),
    ] {
        {
            let mut records = fixture.usage_records.lock().unwrap();
            records[0].outcome = outcome;
            records[0].client_status_code = (kind != "success").then_some(502);
        }
        let response = get(
            &app,
            "records",
            &format!("&kind={kind}&model=coding&currentPage=3&pageSize=10"),
            &cookie,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let data = response_json(response).await;
        assert_eq!(data["currentPage"], 3);
        assert_eq!(data["pageSize"], 10);
        assert_eq!(data["total"], 1);
        let record = &data["items"][0];
        assert_fields(
            record,
            &[
                "id",
                "createdAt",
                "createdAtDisplay",
                "model",
                "route",
                "reasoningEffort",
                "reasoningPreset",
                "clientTransport",
                "upstreamTransport",
                "tokenDetails",
                "billing",
                "latencyMs",
                "firstTokenLatencyMs",
                "latencyDetails",
                "clientIp",
                "userAgent",
                "status",
                "statusCode",
            ],
        );
        assert_eq!(
            record["status"],
            if kind == "all" { "incomplete" } else { kind }
        );
        assert_eq!(record["model"], "coding");
        assert_eq!(record["reasoningEffort"], "xhigh");
        assert!(record["reasoningPreset"].is_null());
        assert_eq!(record["clientTransport"], "http_sse");
        assert_eq!(record["upstreamTransport"], "websocket");
        assert_eq!(record["clientIp"], "192.0.2.42");
        assert_eq!(record["userAgent"], "key-usage-test/1.0");
        assert!(!data.to_string().contains("private-sentinel"));
        if kind == "success" {
            assert_eq!(record["billing"]["totalAmountDisplay"], "$0.1235");
            assert_eq!(record["tokenDetails"]["reasoningOutputTokens"], 40);
            assert_eq!(record["tokenDetails"]["totalTokens"], 1100);
            assert_eq!(record["firstTokenLatencyMs"], 210);
            assert_fields(
                &record["latencyDetails"],
                &[
                    "upstreamResponseMs",
                    "upstreamEngineMs",
                    "upstreamModelTtftMs",
                    "upstreamModelGenerationMs",
                    "upstreamPreVisibleInferenceMs",
                    "firstEventMs",
                    "firstReasoningMs",
                    "firstTextMs",
                ],
            );
            assert_eq!(record["latencyDetails"]["firstEventMs"], 100);
            assert_eq!(record["latencyDetails"]["upstreamResponseMs"], 1000);
            assert_eq!(record["latencyDetails"]["upstreamEngineMs"], 2.450638);
            assert_eq!(record["latencyDetails"]["upstreamModelTtftMs"], 0.0);
            assert_eq!(record["latencyDetails"]["upstreamModelGenerationMs"], 1.75);
            assert_eq!(
                record["latencyDetails"]["upstreamPreVisibleInferenceMs"],
                1.25
            );
            assert!(record["statusCode"].is_null());
        } else {
            assert_eq!(record["statusCode"], 502);
            assert_eq!(record["billing"]["totalAmountDisplay"], "$0.1235");
            assert_eq!(record["tokenDetails"]["totalTokens"], 1100);
        }
    }
    let data = fixture.observations.lock().unwrap();
    assert!(data.errors.is_empty());
    assert_eq!(data.records.len(), 3);
    for (query, status) in data.records.iter().zip([
        UsageRecordStatus::Success,
        UsageRecordStatus::Error(None),
        UsageRecordStatus::All,
    ]) {
        assert_eq!(query.status, status);
        assert_eq!(query.filter.client_api_key_ref.as_deref(), Some("key-42"));
        assert_eq!(query.filter.model_contains.as_deref(), Some("coding"));
        assert!(query.filter.provider_account_ref.is_none());
        assert!(query.filter.provider_kind.is_none());
    }
}

#[tokio::test]
async fn records_show_the_selected_preset_alongside_the_request_effort() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    for (effort, preset) in [("xhigh", "ultra"), ("disabled", "persistent")] {
        {
            let mut records = fixture.usage_records.lock().unwrap();
            let record = &mut records[0];
            record.subagent_kind = None;
            record.reasoning_effort = Some(effort.to_owned());
            record.reasoning_preset = Some(preset.to_owned());
        }
        let data = response_json(get(&app, "records", "&kind=all", &cookie).await).await;
        let record = &data["items"][0];
        assert_eq!(record["reasoningEffort"], effort);
        assert_eq!(record["reasoningPreset"], preset);
    }
}

#[tokio::test]
async fn failed_records_without_usage_keep_token_and_billing_details_unknown() {
    let fixture = fixtures::fixture().await;
    {
        let mut records = fixture.usage_records.lock().unwrap();
        let record = &mut records[0];
        record.outcome = RequestOutcome::Failed;
        record.client_status_code = Some(502);
        record.input_tokens = None;
        record.output_tokens = None;
        record.cached_input_tokens = None;
        record.cache_write_input_tokens = None;
        record.reasoning_output_tokens = None;
        record.image_input_tokens = None;
        record.image_output_tokens = None;
        record.total_tokens = None;
        record.billing = None;
    }
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    let response = get(&app, "records", "&kind=error", &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let data = response_json(response).await;
    let record = &data["items"][0];
    assert_eq!(record["status"], "error");
    assert_eq!(record["statusCode"], 502);
    assert!(record["tokenDetails"].is_null());
    assert!(record["billing"].is_null());
}

#[tokio::test]
async fn missing_admin_and_revoked_sessions_cannot_read_key_usage() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let admin = login(&app, "admin").await;
    let key = login(&app, "key").await;
    for resource in ["overview", "records", "config", "version"] {
        assert_eq!(
            get(&app, resource, "", "").await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get(&app, resource, "", &admin).await.status(),
            StatusCode::FORBIDDEN
        );
        fixture.auth.enabled.store(false, Ordering::SeqCst);
        let response = get(&app, resource, "", &key).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await["type"],
            "/problems/auth/session-required"
        );
        fixture.auth.enabled.store(true, Ordering::SeqCst);
    }
    assert!(fixture.observations.lock().unwrap().records.is_empty());
    assert!(fixture.observations.lock().unwrap().summaries.is_empty());
}

#[tokio::test]
async fn unknown_scope_fields_and_unbounded_queries_are_rejected() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    for resource in ["overview", "records"] {
        for extra in [
            "&clientApiKeyRef=other",
            "&keyId=other",
            "&account=other",
            "&provider=openai",
            "&model=%00",
            "&startTime=duplicate",
        ] {
            assert!(
                get(&app, resource, extra, &cookie)
                    .await
                    .status()
                    .is_client_error()
            );
        }
    }
    for extra in [
        "&currentPage=0",
        "&pageSize=0",
        "&pageSize=101",
        "&kind=unknown",
        "&currentPage=-1",
    ] {
        assert!(
            get(&app, "records", extra, &cookie)
                .await
                .status()
                .is_client_error()
        );
    }
    for range in [
        "startTime=invalid&endTime=invalid",
        "startTime=2026-01-01T00:00:00Z&endTime=2026-09-02T00:00:00Z",
        "startTime=2026-09-02T00:00:00Z&endTime=2026-09-01T00:00:00Z",
    ] {
        let response = app
            .clone()
            .oneshot(cookie_request(
                Method::GET,
                &format!("/api/key-usage/overview?{range}"),
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(fixture.observations.lock().unwrap().summaries.is_empty());
    assert!(fixture.observations.lock().unwrap().records.is_empty());
}

#[tokio::test]
async fn empty_and_non_billable_usage_have_zero_cost_but_unknown_pricing_stays_unknown() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    for (requests, free) in [(0, 0), (2, 2), (2, 1), (2, 0)] {
        {
            let mut data = fixture.observations.lock().unwrap();
            let summary = data.summary.as_mut().unwrap();
            summary.analytics.generation += 1;
            summary.requests = RequestMetrics {
                request_count: requests,
                ..Default::default()
            };
            summary.attempts.costs.clear();
            summary.attempts.cost_coverage = Default::default();
            summary.attempts.cost_coverage.not_billable_count = free;
            summary.attempts.cost_coverage.unavailable_count = requests - free;
            data.trend = Some(Vec::new());
        }
        let data = response_json(get(&app, "overview", "", &cookie).await).await;
        assert_eq!(
            data["summary"]["costUsd"],
            if requests == free {
                json!("0")
            } else {
                Value::Null
            }
        );
        assert_eq!(data["summary"]["costIncomplete"], requests > free);
    }
}

#[tokio::test]
async fn overview_does_not_mask_missing_keys_or_unavailable_observations() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let cookie = login(&app, "key").await;
    fixture.observations.lock().unwrap().summary = None;
    assert_eq!(
        get(&app, "overview", "", &cookie).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    *fixture.client_key.lock().unwrap() = None;
    assert_eq!(
        get(&app, "overview", "", &cookie).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn namespace_errors_remain_json_and_uncacheable() {
    let fixture = fixtures::fixture().await;
    let app = crate::data_plane::api_router_with_admin(fixture.services);
    for (method, path, status) in [
        (Method::GET, "/api/key-usage/missing", StatusCode::NOT_FOUND),
        (
            Method::POST,
            "/api/key-usage/overview",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            Method::POST,
            "/api/key-usage/config",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            Method::POST,
            "/api/key-usage/version",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(empty_request(method, path))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let problem = response_json(response).await;
        assert_eq!(problem["status"], status.as_u16());
        let expected = if status == StatusCode::METHOD_NOT_ALLOWED {
            "/problems/common/method-not-allowed"
        } else {
            "/problems/common/route-not-found"
        };
        assert_eq!(problem["type"], expected);
    }
}
