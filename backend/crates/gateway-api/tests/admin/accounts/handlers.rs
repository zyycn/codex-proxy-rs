//! 验证账号管理接口的身份要求、查询校验与服务调用边界

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use gateway_api::admin;
use tower::ServiceExt as _;

use super::super::{AdminTestFixture, AdminTestState};

fn quota_account(
    enabled: bool,
    authentication_kind: &str,
) -> gateway_admin::model::accounts::AccountPageItem {
    use gateway_core::account::{AccountStatusFacts, CredentialState, QuotaState};
    account_page_item(
        AccountStatusFacts {
            quota_paused: false,
            enabled,
            credential_state: CredentialState::Ready,
            access_token_expires_at: None,
            quota: QuotaState::unknown(),
            cooldown: None,
            last_error_reason: None,
            last_error_message: None,
        },
        chrono::Utc::now(),
        authentication_kind,
    )
}

fn accounts_router(fixture: &AdminTestFixture) -> axum::Router {
    crate::support::with_contract(
        admin::accounts::router::<AdminTestState>().with_state(fixture.state()),
    )
}

#[tokio::test]
async fn account_query_should_point_to_the_invalid_sort_parameter() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = fixture.router();
    for (query, pointer, rule) in [
        ("sortBy=usage", "/sortDirection", "required"),
        ("sortDirection=desc", "/sortBy", "required"),
        (
            "sortBy=status,usage&sortDirection=asc",
            "/sortDirection",
            "invalid",
        ),
        (
            "sortBy=name&sortDirection=asc,desc",
            "/sortDirection",
            "invalid",
        ),
        (
            "sortBy=name,name&sortDirection=asc,desc",
            "/sortBy",
            "invalid",
        ),
        (
            "sortBy=usage,unknown&sortDirection=asc,desc",
            "/sortBy",
            "invalid",
        ),
        ("sortBy=usage,&sortDirection=asc,desc", "/sortBy", "invalid"),
        (
            "sortBy=usage,status&sortDirection=asc,unknown",
            "/sortDirection",
            "invalid",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/admin/accounts?{query}"))
                    .header("x-request-id", "req_invalid_sort")
                    .header(header::COOKIE, "cpr_session=valid-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
        let problem = crate::support::response_json(response).await;
        assert_eq!(problem["errors"][0]["pointer"], pointer, "{query}");
        assert_eq!(
            problem["errors"][0]["type"],
            format!("/problems/validation/{rule}"),
            "{query}"
        );
    }
}

#[tokio::test]
async fn delete_should_validate_the_whole_selection_before_dispatching_to_providers() {
    use serde_json::{Value, json};

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = fixture.router();
    let send = async |body: Value, authenticated: bool| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/admin/accounts/delete")
            .header("x-request-id", "delete-selected")
            .header(header::CONTENT_TYPE, "application/json");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 131072).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let items = (0..=200)
        .map(|i| {
            json!({
                "provider": if i % 2 == 0 { "openai" } else { "xai" },
                "accountId": format!("acct_{i}")
            })
        })
        .collect::<Vec<_>>();
    let single = json!([items[0]]);
    assert_eq!(
        send(single.clone(), false).await.0,
        StatusCode::UNAUTHORIZED
    );
    for invalid in [
        json!({"provider": "openai", "accountIds": ["acct_0"]}),
        json!({"items": single}),
        json!([{"provider":"openai","accountId":"acct_0","extra":true}]),
    ] {
        assert_eq!(
            send(invalid, true).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for invalid in [
        json!([]),
        json!(items),
        json!([items[0], {"provider":"xai","accountId":"acct_0"}]),
    ] {
        assert_eq!(send(invalid, true).await.0, StatusCode::BAD_REQUEST);
    }
    for (invalid, value) in [
        (
            json!([items[0], {"provider":"p-example","accountId":"acct_other"}]),
            "p-example",
        ),
        (
            json!([items[0], items[1], {"provider":"xai","accountId":"bad-id"}]),
            "bad-id",
        ),
    ] {
        let (status, problem) = send(invalid.clone(), true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let pointer = problem["errors"][0]["pointer"].as_str().unwrap();
        assert_eq!(invalid.pointer(pointer).unwrap(), value);
    }
    let (status, response) = send(single, true).await;
    assert_eq!(status, StatusCode::OK);
    let results = response["items"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], "failed");
    assert_eq!(results[0]["problem"]["status"], 404);

    let (status, response) = send(json!(items[..200]), true).await;
    assert_eq!(status, StatusCode::OK);
    let results = response["items"].as_array().unwrap();
    assert_eq!(results.len(), 200);
    assert_eq!(results[0]["status"], "failed");
    assert_eq!(results[0]["problem"]["status"], 404);
    assert_eq!(results[1]["status"], "skipped");
}

#[tokio::test]
async fn quota_operations_match_account_list_capabilities() {
    use gateway_admin::model::provider_credentials::ProviderQuota;
    use gateway_core::routing::ProviderKind;
    use serde_json::Value;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = fixture.router();
    let (ok, rejected) = (StatusCode::OK, StatusCode::BAD_REQUEST);
    let request = async |uri: &str, body: Option<&'static str>, expected: StatusCode| {
        let builder = Request::builder()
            .uri(uri)
            .header("x-request-id", "req_quota_capabilities")
            .header(header::COOKIE, "cpr_session=valid-session");
        let request = match body {
            Some(body) => builder
                .method("POST")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body)),
            None => builder.body(Body::empty()),
        };
        let response = app.clone().oneshot(request.unwrap()).await.unwrap();
        assert_eq!(response.status(), expected, "{uri}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 32768).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        if expected == rejected {
            assert_eq!(value["status"], rejected.as_u16());
            assert!(value["type"].is_string());
        }
        value
    };

    for (provider, auth, enabled, readable, refresh, forecast) in [
        ("openai", "api_key", false, false, rejected, rejected),
        ("openai", "api_key", true, false, ok, rejected),
        ("antigravity", "oauth", true, true, ok, rejected),
        ("xai", "oauth", true, true, ok, ok),
    ] {
        let mut account = quota_account(enabled, auth);
        account.account.provider_kind = ProviderKind::new(provider).unwrap();
        *fixture.account.lock().unwrap() = Some(account);
        *fixture.provider_quota.lock().unwrap() = readable.then(|| ProviderQuota {
            observed_at: Some(chrono::Utc::now()),
            ..Default::default()
        });

        let list = request("/api/admin/accounts", None, ok).await;
        let capabilities = &list["items"][0]["capabilities"];
        assert_eq!(capabilities["quota"], readable);
        assert_eq!(capabilities["quotaRefresh"], refresh == ok);
        assert_eq!(capabilities["quotaForecast"], forecast == ok);

        let quota = request(
            "/api/admin/accounts/quota?accountId=acct_cooldown",
            None,
            ok,
        )
        .await;
        let account = &quota["account"];
        assert_eq!(&account["capabilities"], capabilities);
        assert_eq!(account["quota"]["refreshedAt"].is_string(), readable);

        let result = request(
            "/api/admin/accounts/quota/refresh",
            Some(r#"{"accountId":"acct_cooldown"}"#),
            refresh,
        )
        .await;
        if refresh == ok {
            assert_eq!(result["account"]["id"], "acct_cooldown");
            assert_eq!(&result["account"]["capabilities"], capabilities);
        }
        let report = request(
            "/api/admin/accounts/quota-forecast?accountId=acct_cooldown",
            None,
            forecast,
        )
        .await;
        if forecast == ok {
            assert_eq!(report["accountId"], "acct_cooldown");
            for (index, period) in ["weekly", "monthly"].into_iter().enumerate() {
                let item = &report["forecasts"][index];
                assert_eq!(item["period"], period);
                assert!(item["unavailableReason"].is_string());
            }
        }
    }
}

#[tokio::test]
async fn quota_refresh_requires_admin_valid_id_and_outbound_permission() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut item = quota_account(true, "api_key");
    item.account.outbound_proxy_enabled = false;
    item.account.outbound_proxy_blocked = true;
    *fixture.account.lock().unwrap() = Some(item);
    for (authenticated, id, expected) in [
        (false, "acct_cooldown", StatusCode::UNAUTHORIZED),
        (true, "invalid", StatusCode::UNPROCESSABLE_ENTITY),
        (true, "acct_cooldown", StatusCode::CONFLICT),
    ] {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/admin/accounts/quota/refresh")
            .header("x-request-id", "req_upstream_refresh")
            .header(header::CONTENT_TYPE, "application/json");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = fixture
            .router()
            .oneshot(
                request
                    .body(Body::from(serde_json::json!({"accountId":id}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::CONFLICT {
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["type"], "/problems/account/proxy-paused");
        }
    }
}

#[tokio::test]
async fn account_model_reads_and_refreshes_preserve_provider_observation_time() {
    use chrono::{DateTime, Utc};
    use gateway_admin::model::provider_credentials::{ProviderModel, ProviderModels};
    use gateway_core::{
        account::{AccountStatusFacts, CredentialState, QuotaState},
        routing::UpstreamModelId,
    };
    use gateway_protocol::request::Daybreak;
    use serde_json::json;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let observed_at: DateTime<Utc> = "2026-09-12T08:00:00Z".parse().unwrap();
    *fixture.account.lock().unwrap() = Some(account_page_item(
        AccountStatusFacts {
            quota_paused: false,
            enabled: true,
            credential_state: CredentialState::Ready,
            access_token_expires_at: None,
            quota: QuotaState::unknown(),
            cooldown: None,
            last_error_reason: None,
            last_error_message: None,
        },
        observed_at,
        "api_key",
    ));
    let router = accounts_router(&fixture);
    for observed_at in [Some(observed_at), None] {
        *fixture.provider_models.lock().unwrap() = Some(ProviderModels {
            models: vec![
                ProviderModel {
                    id: UpstreamModelId::new("model-a").unwrap(),
                    name: "Model A".to_owned(),
                    daybreak: vec![Daybreak::Blue, Daybreak::Red],
                },
                ProviderModel {
                    id: UpstreamModelId::new("model-b").unwrap(),
                    name: "Model B".to_owned(),
                    daybreak: Vec::new(),
                },
            ],
            observed_at,
        });
        for (method, uri, body) in [
            (
                "GET",
                "/api/admin/accounts/models?accountId=acct_cooldown",
                "",
            ),
            (
                "POST",
                "/api/admin/accounts/models/refresh",
                r#"{"accountId":"acct_cooldown"}"#,
            ),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-request-id", "req_model_catalog")
                        .header(header::COOKIE, "cpr_session=valid-session")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method} {uri}");
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                value["models"],
                json!([{ "id": "model-a", "label": "model-a", "daybreak":["blue","red"] },{ "id": "model-b", "label": "model-b" }])
            );
            assert_eq!(
                value["observedAt"],
                json!(observed_at.map(|_| "2026-09-12T16:00:00+08:00"))
            );
            assert_eq!(
                value["observedAtDisplay"],
                observed_at.map_or("—", |_| "2026-09-12 16:00:00")
            );
        }
    }
}

#[tokio::test]
async fn account_proxy_binding_is_distinct_from_the_redacted_endpoint() {
    use chrono::Utc;
    use gateway_core::account::OutboundProxy;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let url = Some("socks5h://alice:secret@127.0.0.1:50101");
    for (proxy_id, proxy_url, enabled, requests_blocked) in [
        (Some("proxy-a"), url, true, false),
        (Some("proxy-b"), url, false, false),
        (Some("proxy-c"), url, false, true),
        (None, url, true, false),
        (None, None, true, false),
    ] {
        let mut item = quota_account(true, "oauth");
        item.outbound_proxy_summary =
            proxy_id.map(|_| gateway_admin::model::proxies::AccountProxySummary {
                name: "Tokyo".to_owned(),
                enabled,
                requests_blocked,
                detected_location: None,
                last_test_success: None,
                exit_ipv4: None,
                exit_ipv6: None,
                location_status: "notRequested".to_owned(),
            });
        item.account.outbound_proxy_id = proxy_id.map(str::to_owned);
        item.account.outbound_proxy = proxy_url.map(|url| OutboundProxy::parse(url).unwrap());
        item.account.outbound_proxy_enabled = enabled;
        item.account.outbound_proxy_blocked = requests_blocked;
        item.projection = item
            .account
            .display_status(&Default::default(), Utc::now().into())
            .projection;
        *fixture.account.lock().unwrap() = Some(item);
        let response = accounts_router(&fixture)
            .oneshot(
                Request::builder()
                    .uri("/api/admin/accounts")
                    .header("x-request-id", "req_proxy_binding")
                    .header(header::COOKIE, "cpr_session=valid-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 32768).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let account = &value["items"][0];
        assert_eq!(account["outboundProxyId"], serde_json::json!(proxy_id));
        let summary = &account["outboundProxySummary"];
        if proxy_id.is_some() {
            assert_eq!(summary["name"], "Tokyo");
            assert_eq!(summary["enabled"], enabled);
            assert_eq!(summary["requestsBlocked"], requests_blocked);
            assert_eq!(account["enabled"], true);
            assert_eq!(
                account["status"],
                if requests_blocked {
                    "disabled"
                } else {
                    "normal"
                }
            );
        } else {
            assert!(summary.is_null());
        }
        assert_eq!(
            account["outboundProxyEndpoint"],
            serde_json::json!(proxy_url.map(|_| "socks5h://127.0.0.1:50101"))
        );
        assert!(!String::from_utf8(body.to_vec()).unwrap().contains("secret"));
    }
}

#[tokio::test]
async fn account_cooldown_returns_an_instant_and_server_calculated_recovery() {
    use chrono::{DateTime, Duration, Utc};
    use gateway_core::account::{
        AccountCooldown, AccountCooldownKind, AccountStatusFacts, CredentialState, QuotaState,
    };
    use serde_json::json;

    for zone in ["Asia/Shanghai", "UTC", "Asia/Kathmandu", "America/New_York"] {
        let zone = zone
            .parse::<gateway_core::time::DeploymentTimeZone>()
            .unwrap();
        let fixture = AdminTestFixture::with_timezone(zone).await;
        fixture.auth.insert_session("valid-session");
        for (seconds, kind, expected) in [
            (
                Some(1200),
                AccountCooldownKind::RateLimit,
                Some(json!({"kind": "remaining", "hours": 0, "minutes": 20})),
            ),
            (
                Some(7200),
                AccountCooldownKind::ErrorProtection,
                Some(json!({"kind": "remaining", "hours": 2, "minutes": 0})),
            ),
            (
                Some(7500),
                AccountCooldownKind::ErrorProtectionProbe,
                Some(json!({"kind": "remaining", "hours": 2, "minutes": 5})),
            ),
            (
                Some(-60),
                AccountCooldownKind::ErrorProtectionProbe,
                Some(json!({"kind": "waiting_for_probe"})),
            ),
            (Some(20), AccountCooldownKind::RateLimit, None),
            (None, AccountCooldownKind::RateLimit, None),
        ] {
            let now = Utc::now();
            let until = seconds.map(|seconds| now + Duration::seconds(seconds));
            let facts = AccountStatusFacts {
                quota_paused: false,
                enabled: true,
                credential_state: CredentialState::Ready,
                access_token_expires_at: None,
                quota: QuotaState::unknown(),
                cooldown: until.map(|until| AccountCooldown {
                    until: until.into(),
                    kind,
                }),
                last_error_reason: None,
                last_error_message: None,
            };
            let mut item = account_page_item(facts, now, "oauth");
            let model_until = now + Duration::seconds(8);
            item.model_cooldowns = vec![gateway_core::provider_ports::ProviderScopedCooldown::new(
                gateway_core::account::ProviderAccountId::new(item.account.id.clone()).unwrap(),
                gateway_core::account::CredentialRevision::new(
                    item.account.credential_revision.get(),
                )
                .unwrap(),
                gateway_core::provider_ports::ProviderCooldownScope::upstream_model(
                    gateway_core::routing::UpstreamModelId::new("gpt-5.4").unwrap(),
                ),
                model_until.into(),
            )];
            if kind.is_error_protection() {
                item.protection_rules = vec![gateway_core::account::AccountProtectionMatch {
                    id: "removed-rule".to_owned(),
                    name: "触发时的规则名称".to_owned(),
                }];
            }
            *fixture.account.lock().unwrap() = Some(item);
            let response = accounts_router(&fixture)
                .oneshot(
                    Request::builder()
                        .uri("/api/admin/accounts")
                        .header("x-request-id", "req_cooldown_timezone")
                        .header(header::COOKIE, "cpr_session=valid-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 32768).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let quota = &value["items"][0]["quota"];
            assert_eq!(
                quota["modelRateLimits"],
                serde_json::json!([{
                    "model": "gpt-5.4",
                    "until": zone.local(model_until).to_rfc3339(),
                    "untilDisplay": zone.local(model_until).format("%Y-%m-%d %H:%M:%S").to_string(),
                }])
            );
            if kind.is_error_protection() {
                assert_eq!(quota["rateLimitReason"], "error_protection");
                assert_eq!(
                    quota["protectionRules"],
                    serde_json::json!([
                        {"id":"removed-rule", "name":"触发时的规则名称"}
                    ])
                );
            } else {
                assert_eq!(quota["protectionRules"], serde_json::json!([]));
            }
            match until {
                Some(until) => {
                    assert_eq!(
                        DateTime::parse_from_rfc3339(quota["rateLimitedUntil"].as_str().unwrap())
                            .unwrap()
                            .to_utc(),
                        until
                    );
                    let expected = expected.unwrap_or_else(|| {
                        json!({
                            "kind": "absolute",
                            "value": zone.local(until).format("%Y-%m-%d %H:%M:%S").to_string(),
                        })
                    });
                    assert_eq!(quota["rateLimitRecoveryDisplay"], expected);
                }
                None => {
                    assert!(quota["rateLimitedUntil"].is_null());
                    assert_eq!(quota.get("rateLimitRecoveryDisplay"), Some(&json!(null)));
                }
            }
        }
    }
}

#[tokio::test]
async fn account_quota_refresh_time_uses_server_clock_and_deployment_timezone() {
    use chrono::{DateTime, Duration, Utc};
    use gateway_admin::model::provider_credentials::ProviderQuota;
    use gateway_core::account::{AccountStatusFacts, CredentialState, QuotaState};
    use serde_json::json;

    for zone in ["UTC", "Asia/Shanghai", "Asia/Kathmandu", "America/New_York"] {
        let zone = zone
            .parse::<gateway_core::time::DeploymentTimeZone>()
            .unwrap();
        let fixture = AdminTestFixture::with_timezone(zone).await;
        fixture.auth.insert_session("valid-session");
        let now = Utc::now();
        *fixture.account.lock().unwrap() = Some(account_page_item(
            AccountStatusFacts {
                quota_paused: false,
                enabled: true,
                credential_state: CredentialState::Ready,
                access_token_expires_at: None,
                quota: QuotaState::unknown(),
                cooldown: None,
                last_error_reason: None,
                last_error_message: None,
            },
            now,
            "oauth",
        ));
        let future = now + Duration::days(1);
        let future_display = zone.local(future).format("%Y-%m-%d %H:%M:%S").to_string();
        for (observed_at, expected, display) in [
            (None, json!(null), "—"),
            (Some(now), json!({ "kind": "just_now" }), "刚刚"),
            (
                Some(now - Duration::seconds(90)),
                json!({ "kind": "elapsed", "value": 1, "unit": "minute" }),
                "1 分钟前",
            ),
            (
                Some(now - Duration::hours(25)),
                json!({ "kind": "elapsed", "value": 1, "unit": "day" }),
                "1 天前",
            ),
            (
                Some(future),
                json!({ "kind": "absolute", "value": future_display }),
                future_display.as_str(),
            ),
        ] {
            *fixture.provider_quota.lock().unwrap() = Some(ProviderQuota {
                shift_usage: None,
                paused_windows: Vec::new(),
                upstream: None,
                plan_type: None,
                plan_type_display: None,
                observed_at,
                refresh_token_expires_at: None,
                windows: Vec::new(),
                credits: None,
                weekly_recovery_pending: false,
                limit_reached: false,
                provider_data: None,
            });
            let response = accounts_router(&fixture)
                .oneshot(
                    Request::builder()
                        .uri("/api/admin/accounts")
                        .header("x-request-id", "req_quota_relative_time")
                        .header(header::COOKIE, "cpr_session=valid-session")
                        .header(header::ACCEPT_LANGUAGE, "en")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 32768).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let quota = &value["items"][0]["quota"];
            assert_eq!(quota["refreshedAtRelative"], expected);
            assert_eq!(quota["refreshedAtDisplay"], display);
            let refreshed_at = quota["refreshedAt"]
                .as_str()
                .map(|value| DateTime::parse_from_rfc3339(value).unwrap().to_utc());
            assert_eq!(refreshed_at, observed_at);
        }
    }
}

fn account_page_item(
    facts: gateway_core::account::AccountStatusFacts,
    now: chrono::DateTime<chrono::Utc>,
    authentication_kind: &str,
) -> gateway_admin::model::accounts::AccountPageItem {
    use gateway_admin::model::{
        Revision,
        accounts::{AccountCapacity, AccountPageItem, AccountRecord},
    };
    use gateway_core::account::resolve_account_status;

    AccountPageItem {
        model_cooldowns: Vec::new(),
        outbound_proxy_summary: None,
        platform_icon: None,
        protection_rules: Vec::new(),
        account: AccountRecord {
            quota_paused: false,
            quota_settings: Default::default(),
            auto_use_quota_credits: false,
            outbound_proxy_id: None,
            outbound_proxy_enabled: true,
            outbound_proxy_blocked: false,
            id: "acct_cooldown".to_owned(),
            provider_kind: gateway_core::routing::ProviderKind::new("openai").unwrap(),
            groups: Vec::new(),
            name: "synthetic cooldown account".to_owned(),
            notes: None,
            email: None,
            upstream_user_id: None,
            upstream_account_id: None,
            plan_type: None,
            authentication_kind: authentication_kind.to_owned(),
            credential_revision: Revision::new(1).unwrap(),
            has_refresh_token: authentication_kind == "oauth",
            access_token_expires_at: None,
            next_refresh_at: None,
            enabled: facts.enabled,
            concurrency_limit: None,
            rpm_limit: None,
            weight: Default::default(),
            model_access: Default::default(),
            outbound_proxy: None,
            credential_state: facts.credential_state,
            credential_observed_at: now,
            quota: facts.quota,
            last_error_reason: None,
            last_error_message: None,
            created_at: now,
            updated_at: now,
        },
        capacity: AccountCapacity {
            used_slots: None,
            total_slots: None,
        },
        projection: resolve_account_status(&facts, now.into()),
    }
}

#[tokio::test]
async fn account_usage_preserves_periods_cache_counts_and_missing_values() {
    use chrono::Utc;
    use gateway_admin::model::accounts::{AccountModelUsage, AccountUsage};
    use gateway_admin::model::observability::RequestHealth;
    use gateway_admin::model::provider_credentials::{
        ProviderQuota, ProviderQuotaWindow, QuotaLocalUsageAttribution,
    };
    use gateway_core::account::{AccountStatusFacts, CredentialState, QuotaState};

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let now = Utc::now();
    let reset_at = now + chrono::TimeDelta::days(6);
    let reset_display = gateway_core::time::DeploymentTimeZone::default()
        .local(reset_at)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let facts = AccountStatusFacts {
        quota_paused: false,
        enabled: true,
        credential_state: CredentialState::Ready,
        access_token_expires_at: None,
        quota: QuotaState::unknown(),
        cooldown: None,
        last_error_reason: None,
        last_error_message: None,
    };
    for (provider_kind, authentication_kind, window_kind, read, write) in [
        ("openai", "api_key", "general", Some(13), Some(7)),
        ("openai", "api_key", "general", None, None),
        ("xai", "oauth", "daily", Some(13), Some(7)),
        ("xai", "oauth", "daily", None, None),
        ("antigravity", "oauth", "recent_week", Some(13), Some(7)),
        ("antigravity", "oauth", "recent_week", None, None),
    ] {
        let mut account = account_page_item(facts.clone(), now, authentication_kind);
        account.account.provider_kind =
            gateway_core::routing::ProviderKind::new(provider_kind).unwrap();
        *fixture.account.lock().unwrap() = Some(account);
        let local_usage = AccountUsage {
            account_id: "acct_cooldown".to_owned(),
            request_count: 1,
            success_count: 1,
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: read,
            cache_write_input_tokens: write,
            reasoning_output_tokens: Some(3),
            image_input_tokens: None,
            image_output_tokens: None,
            image_request_count: 0,
            image_request_failed_count: 0,
            total_tokens: Some(120),
            cost_coverage: Default::default(),
            costs: Vec::new(),
            last_used_at: Some(now),
            request_buckets: vec![gateway_admin::model::accounts::AccountRequestBucket {
                bucket_start: now,
                request_count: 1,
            }],
            models: [
                (
                    "mixed",
                    RequestHealth::from_counts(1, 2, 3, 1, 1),
                    Some(now),
                ),
                ("failed", RequestHealth::from_counts(0, 1, 0, 0, 0), None),
                ("no-sample", RequestHealth::from_counts(0, 1, 1, 0, 1), None),
            ]
            .into_iter()
            .map(|(model, health, last_used_at)| AccountModelUsage {
                model: model.to_owned(),
                request_count: u64::from(last_used_at.is_some()),
                health,
                input_tokens: None,
                output_tokens: None,
                cached_input_tokens: None,
                cache_write_input_tokens: None,
                reasoning_output_tokens: None,
                image_input_tokens: None,
                image_output_tokens: None,
                image_request_count: 0,
                image_request_failed_count: 0,
                total_tokens: None,
                cost_coverage: Default::default(),
                costs: Vec::new(),
                last_used_at,
            })
            .collect(),
        };
        *fixture.account_usage.lock().unwrap() = vec![local_usage.clone()];
        let group_denied = provider_kind == "antigravity" && read.is_some();
        *fixture.provider_quota.lock().unwrap() =
            (authentication_kind == "oauth").then(|| ProviderQuota {
                windows: vec![ProviderQuotaWindow {
                    upstream: None,
                    key: "model-weekly".to_owned(),
                    group: "shortTerm".to_owned(),
                    label: "周额度".to_owned(),
                    limit_id: Some("model-group".to_owned()),
                    limit_name: None,
                    role: None,
                    local_usage_attribution: if group_denied {
                        QuotaLocalUsageAttribution::Models(
                            gateway_admin::model::provider_credentials::QuotaModelGroup {
                                ids: ["mixed".to_owned()].into(),
                                usage_since: None,
                                denied_until: Some(reset_at),
                            },
                        )
                    } else {
                        QuotaLocalUsageAttribution::Unavailable
                    },
                    window_seconds: Some(604_800),
                    used_percent: Some(25.0),
                    reset_at: Some(reset_at),
                    limit_reached: false,
                    local_usage: None,
                    provider_data: None,
                }],
                ..Default::default()
            });
        let response = accounts_router(&fixture)
            .oneshot(
                Request::builder()
                    .uri("/api/admin/accounts")
                    .header("x-request-id", "req_account_usage_contract")
                    .header(header::COOKIE, "cpr_session=valid-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 32768).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "{value}");
        let capabilities = &value["items"][0]["capabilities"];
        assert_eq!(capabilities["quotaForecast"], provider_kind == "xai");
        assert_eq!(capabilities["quotaRefresh"], true);
        let usage = &value["items"][0]["usage"];
        assert_eq!(usage["windowKind"], window_kind);
        assert_eq!(usage["models"][0]["successRateDisplay"], "33.3%");
        assert!((usage["models"][0]["successRate"].as_f64().unwrap() - 100.0 / 3.0).abs() < 0.001);
        assert_eq!(usage["models"][1]["successRate"], 0.0);
        assert_eq!(usage["models"][1]["successRateDisplay"], "0.0%");
        assert!(usage["models"][1]["lastUsedAt"].is_null());
        assert!(usage["models"][2]["successRate"].is_null());
        assert_eq!(usage["models"][2]["successRateDisplay"], "—");
        assert_eq!(usage["requestCount"], 1);
        assert_eq!(usage["totalTokens"], 120);
        if authentication_kind == "oauth" {
            let window = &value["items"][0]["quota"]["windows"][0];
            assert_eq!(window["usedPercent"], 25.0);
            let raw = window["resetAt"].as_str().unwrap();
            assert_eq!(chrono::DateTime::parse_from_rfc3339(raw).unwrap(), reset_at);
            assert_eq!(window["resetAtDisplay"], reset_display);
            if group_denied {
                assert_eq!(window["localUsage"]["totalTokens"], 120);
                assert_eq!(window["groupDeniedUntil"], raw);
                assert_eq!(window["groupDeniedUntilDisplay"], reset_display);
            } else {
                assert!(window["localUsage"].is_null());
                assert!(window.get("groupDeniedUntil").is_none());
                assert!(window.get("groupDeniedUntilDisplay").is_none());
            }
        }
        assert_eq!(usage["cachedInputTokens"], serde_json::json!(read));
        assert_eq!(usage["cacheWriteInputTokens"], serde_json::json!(write));
        assert_eq!(
            usage["cachedInputTokensDisplay"],
            if read.is_some() { "13" } else { "—" }
        );
        assert_eq!(
            usage["cacheWriteInputTokensDisplay"],
            if write.is_some() { "7" } else { "—" }
        );
        fixture.account_usage.lock().unwrap().clear();
        let response = accounts_router(&fixture)
            .oneshot(
                Request::builder()
                    .uri("/api/admin/accounts")
                    .header("x-request-id", "req_empty_account_usage_contract")
                    .header(header::COOKIE, "cpr_session=valid-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 32768).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let usage = &value["items"][0]["usage"];
        assert_eq!(usage["windowKind"], window_kind);
        assert!(usage["totalTokens"].is_null());
        assert_eq!(usage["models"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn connection_update_requires_admin_and_validates_before_calling_the_service() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let input = serde_json::json!({
        "accountId":"acct_api",
        "enabled":true,
        "concurrencyLimit":null,
        "weight":1,
        "groupIds":[],
        "connection":{"baseUrl":"https://api.example.invalid/v1", "transport":"http"}
    });
    for (authenticated, transport, oauth, expected) in [
        (false, Some("http"), false, StatusCode::UNAUTHORIZED),
        (
            true,
            Some("invalid"),
            false,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // 夹具没有凭据 Store，合法输入必须进入服务，不能按普通设置静默保存
        (true, Some("http"), false, StatusCode::SERVICE_UNAVAILABLE),
        (true, Some("http"), true, StatusCode::SERVICE_UNAVAILABLE),
        (true, None, false, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let mut input = input.clone();
        if let Some(transport) = transport {
            input["connection"]["transport"] = serde_json::json!(transport);
        } else {
            input["connection"]
                .as_object_mut()
                .unwrap()
                .remove("transport");
        }
        if oauth {
            input["connection"]
                .as_object_mut()
                .unwrap()
                .remove("baseUrl");
        }
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/admin/accounts/update")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-request-id", "req_connection_update");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = fixture
            .router()
            .oneshot(request.body(Body::from(input.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}

#[tokio::test]
async fn account_icon_requires_a_known_preset_before_mutation() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (name, expected) in [
        ("DeepSeek", StatusCode::SERVICE_UNAVAILABLE),
        ("", StatusCode::SERVICE_UNAVAILABLE),
        ("Unlisted", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "https://example.invalid/logo.svg",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let settings = serde_json::json!({
            "platformIcon": name, "enabled": true,
            "concurrencyLimit": null, "weight": 1, "groupIds": []
        });
        for (route, payload) in [
            (
                "update",
                serde_json::json!({
                    "accountId": "acct_api", "platformIcon": name, "enabled": true,
                    "concurrencyLimit": null, "weight": 1, "groupIds": []
                }),
            ),
            (
                "import",
                serde_json::json!({"provider": "openai", "data": {}, "settings": settings}),
            ),
            (
                "oauth/complete",
                serde_json::json!({
                    "provider": "xai", "flowId": "flow-test", "callbackUrl": "code", "settings": settings
                }),
            ),
        ] {
            let request = Request::post(format!("/api/admin/accounts/{route}"))
                .header("x-request-id", "req_account_icon")
                .header(header::COOKIE, "cpr_session=valid-session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            let response = fixture.router().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if expected == StatusCode::UNPROCESSABLE_ENTITY {
                assert_eq!(status, expected, "{route}: {name}");
                assert_eq!(body["type"], "/problems/validation");
                assert_eq!(body["errors"][0]["pointer"], "/platformIcon");
                assert_eq!(body["errors"][0]["type"], "/problems/validation/invalid");
            } else if route == "update" {
                assert_eq!(status, expected, "{route}: {name}");
            } else {
                // 夹具 Provider 未实现导入和授权，合法图标应通过校验并到达 Provider
                assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {name}: {body}");
                assert_eq!(body["type"], "/problems/provider/unsupported");
            }
        }
    }
}

#[tokio::test]
async fn personal_info_and_subscription_require_admin_and_a_valid_account_query() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (query, authenticated, expected) in [
        ("?accountId=acct_test", false, StatusCode::UNAUTHORIZED),
        ("", true, StatusCode::BAD_REQUEST),
        ("?accountId=bad", true, StatusCode::UNPROCESSABLE_ENTITY),
        (
            "?accountId=acct_test&refresh=true",
            true,
            StatusCode::BAD_REQUEST,
        ),
        // 此夹具未提供账号 Store，合法查询应透传服务不可用，而非绕过查询
        (
            "?accountId=acct_test",
            true,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        for resource in ["personal-info", "subscription"] {
            let mut request = Request::builder()
                .uri(format!("/api/admin/accounts/{resource}{query}"))
                .header("x-request-id", "req_personal_info");
            if authenticated {
                request = request.header(header::COOKIE, "cpr_session=valid-session");
            }
            let response = fixture
                .router()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{query}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
}

#[tokio::test]
async fn quota_forecast_requires_admin_and_valid_account_query() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (uri, authenticated, expected) in [
        (
            "/api/admin/accounts/quota-forecast?accountId=acct_test",
            false,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "/api/admin/accounts/quota-forecast",
            true,
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/admin/accounts/quota-forecast?accountId=bad",
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "/api/admin/accounts/quota-forecast?accountId=acct_test&refresh=true",
            true,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let mut request = Request::builder()
            .uri(uri)
            .header("x-request-id", "req_forecast");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = fixture
            .router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{uri}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["status"], expected.as_u16());
        assert!(value["type"].is_string());
    }
}

#[tokio::test]
async fn concurrency_details_require_admin_validate_paging_and_report_lease_time() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    *fixture.account.lock().unwrap() = Some(account_page_item(
        gateway_core::account::AccountStatusFacts {
            quota_paused: false,
            enabled: true,
            credential_state: gateway_core::account::CredentialState::Ready,
            access_token_expires_at: None,
            quota: gateway_core::account::QuotaState::unknown(),
            cooldown: None,
            last_error_reason: None,
            last_error_message: None,
        },
        chrono::Utc::now(),
        "api_key",
    ));
    let router = accounts_router(&fixture);
    for (authenticated, query, expected) in [
        (false, "accountId=acct_cooldown", StatusCode::UNAUTHORIZED),
        (
            true,
            "accountId=acct_cooldown&page=0",
            StatusCode::BAD_REQUEST,
        ),
        (
            true,
            "accountId=acct_cooldown&pageSize=101",
            StatusCode::BAD_REQUEST,
        ),
        (
            true,
            "accountId=acct_cooldown&page=4294967295&pageSize=100",
            StatusCode::BAD_REQUEST,
        ),
        (true, "accountId=acct_missing", StatusCode::NOT_FOUND),
        (
            true,
            "accountId=acct_cooldown&page=2&pageSize=20",
            StatusCode::OK,
        ),
    ] {
        let mut request = Request::builder()
            .uri(format!("/api/admin/accounts/concurrency?{query}"))
            .header("x-request-id", "req_concurrency");
        if authenticated {
            request = request.header(header::COOKIE, "cpr_session=valid-session");
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{query}");
        if expected == StatusCode::OK {
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["total"], 21);
            assert_eq!(value["page"], 2);
            assert_eq!(value["entries"][0]["occupiedMs"], 5000);
            assert_eq!(value["entries"][0]["clientIp"], "2001:db8::376");
            assert_eq!(
                value["entries"][0]["startedAtDisplay"],
                "2026-10-17 07:59:45"
            );
        }
    }
}

#[tokio::test]
async fn plugin_dispatch_reads_capacity_and_queues_and_updates_accounts_without_credentials() {
    use gateway_core::engine::middleware::http as contract;
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};

    let fixture = AdminTestFixture::new().await;
    *fixture.account.lock().unwrap() = Some(quota_account(true, "api_key"));
    let bundle = crate::data_plane::api_bundle(
        fixture.services,
        gateway_api::ApiConfig {
            asset_directory: std::env::temp_dir(),
            cors_allowed_origins: Vec::new(),
            request_timeout_seconds: None,
            request_id_header: "x-request-id".into(),
        },
    );
    let dispatcher = bundle.dispatcher();
    let dispatch = async |uri: &str, input: Option<Value>| {
        let context = contract::Context {
            plugin_instance_id: Some("installed-plugin".into()),
            request_id: "maintenance".into(),
            call_id: "admin-child".into(),
            parent_call_id: Some("maintenance-call".into()),
            extensions: Default::default(),
            plan: None,
            cancellation: Default::default(),
        };
        let request = match input {
            None => Request::get(uri).body(contract::empty_body()),
            Some(data) => Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(
                    http_body_util::Full::new(bytes::Bytes::from(data.to_string()))
                        .map_err(|never| match never {})
                        .boxed_unsync(),
                ),
        }
        .unwrap();
        let response = dispatcher.dispatch(context, request).await.unwrap();
        let status = response.status();
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let groups = dispatch("/api/admin/account-groups", None).await;
    let group = groups["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == super::super::PRIMARY_GROUP_ID)
        .unwrap();
    assert!(group["capacity"]["totalSlots"].is_number());
    let queues = dispatch(
        "/api/admin/queues",
        Some(json!({"accountIds":["acct_cooldown"],"clientKeyIds":["key-1"]})),
    )
    .await;
    assert_eq!(queues["accounts"][0]["ordinary"]["waiting"], 2);
    assert_eq!(queues["clientKeys"][0]["waiting"], 1);
    assert_eq!(queues["clientKeys"][0]["inFlight"], 4);
    dispatch(
        "/api/admin/accounts/update",
        Some(json!({
            "accountId": "acct_cooldown",
            "enabled": false,
            "concurrencyLimit": 4,
            "weight": 7,
            "name": "renamed",
            "groupIds": [group["id"]]
        })),
    )
    .await;
    let (command, context) = fixture.account_update.lock().unwrap().take().unwrap();
    assert_eq!(
        command.group_ids[0].as_str(),
        super::super::PRIMARY_GROUP_ID
    );
    assert_eq!(command.weight.get(), 7);
    assert_eq!(command.name.as_deref(), Some("renamed"));
    assert_eq!(command.concurrency_limit.unwrap().get(), 4);
    assert!(!command.enabled);
    assert_eq!(context.actor, gateway_admin::model::MutationActor::System);
    assert_eq!(
        context.request_id,
        "plugin:installed-plugin:call:admin-child:request:maintenance"
    );
}

#[tokio::test]
async fn native_account_directory_and_import_do_not_accept_plugin_platforms() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = fixture.router();
    for (method, path, body) in [
        ("GET", "/api/admin/accounts?provider=p-team-a", ""),
        ("GET", "/api/admin/accounts?provider=P-team-a", ""),
        (
            "POST",
            "/api/admin/accounts/import",
            r#"{"provider":"p-team-a","data":{"id":"fixture"}}"#,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::COOKIE, "cpr_session=valid-session")
                    .header("x-request-id", "req_provider_scope")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}"
        );
        let bytes = to_bytes(response.into_body(), 32768).await.unwrap();
        let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["type"], "/problems/validation");
        assert_eq!(error["errors"][0]["pointer"], "/provider");
    }
}
