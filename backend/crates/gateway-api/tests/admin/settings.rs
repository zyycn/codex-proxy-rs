//! 验证运行设置接口的输入校验、完整投影与持久化结果

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use gateway_api::admin::settings::{self, UpdateRuntimeSettingsRequest};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{AdminTestFixture, AdminTestState};

fn app(state: AdminTestState) -> Router {
    settings::router::<AdminTestState>().with_state(state)
}

fn request(method: Method, path: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, "cpr_session=valid-session")
        .header("x-request-id", "req_admin_settings");
    let body = if let Some(value) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(value.to_string())
    } else {
        Body::empty()
    };
    builder.body(body).expect("build settings request")
}

async fn response_json(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read response body");
    serde_json::from_slice(&bytes).expect("parse response JSON")
}

#[test]
fn backup_settings_report_secret_presence_without_serializing_the_secret() {
    use gateway_admin::model::backup::BackupSettings;
    use gateway_api::admin::backups::BackupSettingsView;

    for configured in [false, true] {
        let settings = BackupSettings {
            storage_revision: 1,
            endpoint: None,
            region: None,
            bucket: None,
            access_key_id: None,
            secret_access_key: configured.then(|| secrecy::SecretString::from("fixture-secret")),
            prefix: None,
            force_path_style: false,
            schedule_enabled: false,
            cron_expression: None,
            schedule_timezone: None,
            retention_days: 0,
            retention_count: 0,
            next_run_at: None,
            last_verified_at: None,
            updated_at: chrono::Utc::now(),
        };
        let response = serde_json::to_value(BackupSettingsView::from((
            settings,
            gateway_api::TimePresenter::new(Default::default()),
        )))
        .unwrap();
        assert_eq!(response["secretConfigured"], configured);
        assert!(response.get("secretAccessKey").is_none());
        assert!(!response.to_string().contains("fixture-secret"));
    }
}

fn update_body() -> Value {
    let mut body = json!({
        "configRevision": 7,
        "openaiWebsocketPool": {"maxAgeMs":3300000,"maxConnecting":8,"fastPathBudgetMs":800,"idleTimeoutMs":300000,"streamIdleTimeoutMs":300000},
        "openaiRequestSettings": {"requestCountry": {"mode":"follow_location"}, "correlationScope":"client_account", "oauthGuardianReviewModel":true,"residency": null, "accountRoutingOverride": null},
        "codexPrivacyPolicy": {"enabled":false,"onError":"skip_rule","rules":[]},
        "requestLocationEnabled": false,
        "requestLocation": {"country":"US", "region":"Ohio", "city":"Piketon", "timezone":"America/New_York"},
        "modelMappings": {
            "gpt-5.4": "gpt-5.5",
            "grok-latest": "grok-4.5"
        },
        "providerSettings": {},
        "refreshMarginSeconds": 1800,
        "refreshConcurrency": 4,
        "maxConcurrentPerAccount": 5,
        "maxWaitingPerKey": 0,
        "maxWaitingPerAccount": 0,
        "openaiGuardianReservedConcurrency": 0,
        "accountAffinity": "strict",
        "maxAccountRotations": 3,
        "sessionAffinityTtlHours": 24,
        "keyQueueTimeoutSeconds": 30,
        "accountQueueTimeoutSeconds": 30,
        "switchAccountOnQueueFailure": false,
        "maxSameAccountRetries": 3,
        "maxRetryAfterSeconds": 240,
        "overloadWaitAction": "switch_account",
        "overloadRetryDelaysSeconds": [30, 60, 120],
        "responsesMaxDecompressedBodyBytes": 67108864,
        "rotationStrategy": "round_robin",
        "smartScheduling": gateway_core::account::SmartSchedulingConfig::default(),
        "quotaResetWindowWeights": gateway_core::account::QuotaResetConfig::default(),
        "minCodexDesktopVersion": "26.825.6671",
        "minCodexCliVersion": "0.40.0",
        "usageRetentionDays": 31,
        "opsEventRetentionDays": 31,
        "auditRetentionDays": 91,
        "promptRewriteRules": [],
        "accountErrorProtection": gateway_core::account::AccountErrorProtection::default(),
        "accountWarmupEnabled": false,
        "accountWarmupCron": "0 8 * * *",
        "accountWarmupModel": null,
        "resetCreditOnLowWeeklyQuota": false,
        "resetCreditLeadMinutes": 10,
        "resetCreditMaxWeeklyRemainingPercent": null
    });
    body["maxRpmPerAccount"] = json!(0);
    body["resetCreditAlsoOnExpiry"] = json!(false);
    body["sessionErrorProtection"] =
        json!(gateway_core::account::SessionErrorProtection::default());
    body["migrateSessionOnAccountLoss"] = json!(true);
    body["requireCodexClient"] = json!(false);
    body
}

#[tokio::test]
async fn location_detection_requires_auth_and_leaves_saved_settings_unchanged() {
    let fixture = AdminTestFixture::new().await;
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/location/detect",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    fixture.auth.insert_session("valid-session");
    let before = response_json(
        app(fixture.state())
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap(),
    )
    .await;
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/location/detect",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["data"],
        json!({
            "status": "detected",
            "location": {"country": "JP", "region": "Tokyo", "city": "Tokyo", "timezone": "Asia/Tokyo"}
        })
    );
    let after = response_json(
        app(fixture.state())
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(before, after);
}

#[tokio::test]
async fn privacy_save_requires_provider_validation_and_preview_requires_admin_auth() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    let policy = json!({"enabled":true,"onError":"reject_request","rules":[{
        "id":"auth","name":"自定义认证头","enabled":true,"steps":[{
            "scope":"request_header","selector":"authorization","action":"remove_field","pattern":null,
            "replacement":"","value":null,"replaceAll":true,"caseInsensitive":false,"multiLine":false
        }]
    }]});
    body["codexPrivacyPolicy"] = policy.clone();
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await["data"]["codexPrivacyPolicy"],
        json!({"enabled":false,"onError":"skip_rule","rules":[]})
    );
    let response = app(fixture.state())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/admin/settings/privacy/preview")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"policy":policy,"body":{},"headers":{},"turnMetadata":null}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn error_protection_rules_round_trip_and_invalid_policy_does_not_replace_them() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    let policy = json!({
        "enabled": true,
        "rules": [{
            "id": "custom-rejection", "name": "自定义上游拒绝",
            "conditions": [
                {"field": "provider", "operator": "equals", "values": ["openai", "xai"], "ignoreCase": false},
                {"field": "code", "operator": "equals", "values": ["custom_vendor_rejection", null], "ignoreCase": true},
                {"field": "message", "operator": "contains", "values": ["please pause"], "ignoreCase": false}
            ]
        }],
        "threshold": 3, "windowSeconds": 120, "durationSeconds": 300,
        "probeEnabled": false, "probeModel": null
    });
    let session = json!({
        "enabled": true, "rules": policy["rules"].clone(),
        "threshold": 2, "windowSeconds": 600, "durationSeconds": 3600,
        "message": "请在 {remaining_seconds} 秒后重试"
    });
    body["sessionErrorProtection"] = session.clone();
    body["accountErrorProtection"] = policy.clone();
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = response_json(response).await;
    assert_eq!(saved["data"]["accountErrorProtection"], policy);
    body["configRevision"] = saved["data"]["configRevision"].clone();

    assert_eq!(saved["data"]["sessionErrorProtection"], session);
    for (name, value) in [
        ("message", json!("")),
        ("message", json!("one\ntwo")),
        ("message", json!("文".repeat(1025))),
        ("rules", json!([])),
        ("threshold", json!(1)),
        ("probeEnabled", json!(true)),
    ] {
        let mut invalid = body.clone();
        invalid["sessionErrorProtection"][name] = value;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(invalid),
            ))
            .await
            .unwrap();
        let expected = if name == "probeEnabled" {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(response.status(), expected, "{name}");
    }
    let mut invalid_policies = Vec::new();
    let mut empty = policy.clone();
    empty["rules"] = json!([]);
    invalid_policies.push(empty);
    let mut provider_only = policy.clone();
    provider_only["rules"][0]["conditions"] = json!([
        {"field": "provider", "operator": "equals", "values": ["openai"], "ignoreCase": false}
    ]);
    invalid_policies.push(provider_only);
    let mut empty_contains = policy.clone();
    empty_contains["rules"][0]["conditions"][2]["values"] = json!(["  "]);
    invalid_policies.push(empty_contains);
    for invalid in invalid_policies {
        body["accountErrorProtection"] = invalid;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    let loaded = response_json(response).await;
    assert_eq!(loaded["data"]["accountErrorProtection"], policy);
    assert_eq!(loaded["data"]["sessionErrorProtection"], session);
    assert_eq!(
        loaded["data"]["configRevision"],
        saved["data"]["configRevision"]
    );
}

#[test]
fn prompt_rewrite_requires_names_and_prefixes_and_rejects_unknown_fields() {
    let mut baseline = update_body();
    baseline["promptRewriteRules"] = json!([{
        "name":"规则", "matchMode":"prefix", "pattern":"prefix", "replacement":""
    }]);
    serde_json::from_value::<UpdateRuntimeSettingsRequest>(baseline.clone()).unwrap();
    for (field, value) in [
        ("unknownField", Some(json!(true))),
        ("pattern", Some(json!(""))),
        ("name", None),
        ("matchMode", None),
        ("matchMode", Some(json!("unknown"))),
        ("name", Some(json!(""))),
        ("name", Some(json!("  "))),
    ] {
        let mut body = baseline.clone();
        let rule = &mut body["promptRewriteRules"][0];
        if let Some(value) = value {
            rule[field] = value;
        } else {
            rule.as_object_mut().unwrap().remove(field).unwrap();
        }
        assert!(
            serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn prompt_rewrite_preview_uses_runtime_matching_and_rejects_invalid_rules() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = json!({
        "rule": {"name":"DSH", "matchMode":"regex", "pattern":"(?i)you are (DSH)", "replacement":"Agent $1"},
        "text":"You are DSH\nKeep this"
    });
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/prompt-rewrite/preview",
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["data"],
        json!({"matched":true,"output":"Agent DSH\nKeep this"})
    );
    body["rule"]["pattern"] = json!("[");
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/prompt-rewrite/preview",
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let mut update = update_body();
    update["promptRewriteRules"] = json!([body["rule"].clone()]);
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(update),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn scheduling_settings_round_trip_and_invalid_updates_leave_the_saved_value_intact() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    let custom = json!({"loadWeight": 2.0, "quotaWeight": 0.0, "healthWeight": 1.0, "latencyWeight": 0.5, "resetWeight": 1.2, "queueWeight": 2.3, "resetWindowWeights":{"fiveHour":0.0,"weekly":1.5,"monthly":0.0}});
    body["smartScheduling"] = custom.clone();
    let windows = json!({"fiveHour":0.0,"weekly":1.0,"monthly":0.0,"toleranceMinutes":30});
    body["quotaResetWindowWeights"] = windows.clone();
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["data"]["smartScheduling"], custom);
    assert_eq!(response["data"]["quotaResetWindowWeights"], windows);
    body["configRevision"] = response["data"]["configRevision"].clone();
    assert_eq!(
        response["data"]["quotaResetWindowWeightsDefaults"],
        json!({"fiveHour":0.0,"weekly":0.0,"monthly":0.0,"toleranceMinutes":0})
    );
    assert_eq!(
        response["data"]["smartSchedulingDefaults"],
        json!(gateway_core::account::SmartSchedulingConfig::default())
    );
    let mut invalid_values = vec![
        json!(null),
        json!({}),
        json!({"loadWeight":0,"quotaWeight":0,"healthWeight":0,"latencyWeight":0,"resetWeight":0,"queueWeight":0}),
        json!({"loadWeight":0.01,"quotaWeight":1,"healthWeight":1,"latencyWeight":1,"resetWeight":0,"queueWeight":0}),
    ];
    for field in ["resetWeight", "queueWeight"] {
        for value in [json!(-0.1), json!(10.1), json!(0.01), json!(null)] {
            let mut invalid = custom.clone();
            invalid[field] = value;
            invalid_values.push(invalid);
        }
        let mut missing = custom.clone();
        missing.as_object_mut().unwrap().remove(field).unwrap();
        invalid_values.push(missing);
    }
    let invalid_windows = [
        json!({}),
        json!({"weekly":1}),
        json!(null),
        json!({"fiveHour":0,"weekly":1.23,"monthly":0}),
        json!({"fiveHour":-1,"weekly":1,"monthly":0}),
        json!({"fiveHour":0,"weekly":1,"monthly":10.1}),
        json!({"fiveHour":0,"weekly":1,"monthly":0,"unknownField":true}),
    ];
    let mut invalid_quota = vec![json!({"fiveHour":0,"weekly":1,"monthly":0})];
    for mut windows in invalid_windows {
        let mut invalid = custom.clone();
        invalid["resetWindowWeights"] = windows.clone();
        invalid_values.push(invalid);
        if windows.is_object() {
            windows["toleranceMinutes"] = json!(30);
        }
        invalid_quota.push(windows);
    }
    let mut invalid_smart = custom.clone();
    invalid_smart["resetWindowWeights"]["toleranceMinutes"] = json!(30);
    invalid_values.push(invalid_smart);
    for minutes in [json!(-1), json!(1.5), json!(1441), json!(null)] {
        let mut invalid = windows.clone();
        invalid["toleranceMinutes"] = minutes;
        invalid_quota.push(invalid);
    }
    for (field, invalid) in invalid_values
        .into_iter()
        .map(|value| ("smartScheduling", value))
        .chain(
            invalid_quota
                .into_iter()
                .map(|value| ("quotaResetWindowWeights", value)),
        )
    {
        let mut invalid_body = body.clone();
        invalid_body[field] = invalid;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(invalid_body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for field in ["smartScheduling", "quotaResetWindowWeights"] {
        let mut missing = body.clone();
        missing.as_object_mut().unwrap().remove(field).unwrap();
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(missing),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    let saved = response_json(response).await;
    assert_eq!(saved["data"]["smartScheduling"], custom);
    assert_eq!(saved["data"]["quotaResetWindowWeights"], windows);
}

#[test]
fn settings_request_should_reject_unknown_rotation_strategy() {
    let mut body = update_body();
    body["rotationStrategy"] = json!("random");
    let request: UpdateRuntimeSettingsRequest =
        serde_json::from_value(body).expect("decode settings");

    assert_eq!(request.validate().unwrap_err().field(), "rotationStrategy");
}

#[tokio::test]
async fn request_retention_round_trips_and_invalid_days_do_not_replace_it() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    for days in [1, 31, 32, 365, 3650, u32::MAX] {
        body["usageRetentionDays"] = json!(days);
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved = response_json(response).await;
        assert_eq!(saved["data"]["usageRetentionDays"], days);
        body["configRevision"] = saved["data"]["configRevision"].clone();
    }
    for (days, expected_status) in [
        (json!(0), StatusCode::BAD_REQUEST),
        (json!(u64::from(u32::MAX) + 1), StatusCode::BAD_REQUEST),
        (json!(-1), StatusCode::UNPROCESSABLE_ENTITY),
        (json!(1.5), StatusCode::UNPROCESSABLE_ENTITY),
        (json!(null), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        body["usageRetentionDays"] = days;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status);
    }
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["data"]["usageRetentionDays"],
        u32::MAX
    );
}

#[test]
fn settings_request_accepts_unlimited_default_account_concurrency() {
    let mut body = update_body();
    body["maxConcurrentPerAccount"] = json!(0);
    let request: UpdateRuntimeSettingsRequest =
        serde_json::from_value(body).expect("decode settings");
    request.validate().expect("zero means unlimited");
}

#[test]
fn warmup_cron_is_required_and_may_be_empty_only_when_disabled() {
    for (enabled, cron, valid) in [
        (false, "", true),
        (true, "", false),
        (false, "08:00", false),
        (true, "0 8 * * MON-FRI", true),
        (true, "60 8 * * *", false),
        (true, "0 8 * * *;30 13 * * *", true),
        (true, "0 8 * * *\n30 13 * * *", false),
        (true, "0 8 * * *;60 13 * * *", false),
        (false, "0 8 * * *;", false),
        (true, "0 8 * * *;;30 13 * * *", false),
        (true, "0 8 * * *\r\n30 13 * * *", false),
    ] {
        let mut body = update_body();
        body["accountWarmupEnabled"] = json!(enabled);
        body["accountWarmupCron"] = json!(cron);
        body["accountWarmupModel"] = json!("test-model");
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        let result = request.validate();
        assert_eq!(result.is_ok(), valid, "{enabled}: {cron:?}");
        if let Err(error) = result {
            assert_eq!(error.field(), "accountWarmupCron");
        }
    }
    let mut oversized = update_body();
    oversized["accountWarmupCron"] = json!(["* * * * *"; 26].join(";"));
    let request: UpdateRuntimeSettingsRequest = serde_json::from_value(oversized).unwrap();
    assert_eq!(request.validate().unwrap_err().field(), "accountWarmupCron");

    let mut missing = update_body();
    missing.as_object_mut().unwrap().remove("accountWarmupCron");
    assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(missing).is_err());
}

#[test]
fn settings_request_requires_model_when_warmup_is_enabled() {
    let mut body = update_body();
    body["accountWarmupEnabled"] = json!(true);
    let request: UpdateRuntimeSettingsRequest =
        serde_json::from_value(body).expect("decode settings");

    assert_eq!(
        request.validate().unwrap_err().field(),
        "accountWarmupModel"
    );
}

#[test]
fn settings_request_should_reject_non_semver_client_min() {
    let mut body = update_body();
    body["minCodexCliVersion"] = json!("v0.40.0");
    let request: UpdateRuntimeSettingsRequest =
        serde_json::from_value(body).expect("decode settings");

    assert_eq!(
        request.validate().unwrap_err().field(),
        "minCodexCliVersion"
    );
}

#[test]
fn settings_response_formats_update_time_in_deployment_timezone() {
    use chrono::{TimeZone as _, Utc};
    use gateway_api::admin::settings::RuntimeSettingsView;

    let mut settings = super::test_runtime_settings();
    settings.updated_at = Utc.with_ymd_and_hms(2026, 8, 2, 10, 30, 0).unwrap();
    let value = serde_json::to_value(RuntimeSettingsView::from((
        settings,
        gateway_api::TimePresenter::new(Default::default()),
    )))
    .expect("serialize view");

    assert_eq!(value["updatedAt"], "2026-08-02T10:30:00Z");
    assert_eq!(value["updatedAtDisplay"], "2026-08-02 18:30:00");
}

#[test]
fn settings_service_contract_flattens_values_and_rejects_unknown_fields() {
    use gateway_admin::model::settings::{ReplaceRuntimeSettings, RuntimeSettings};

    let current = super::test_runtime_settings();
    let mut record = serde_json::to_value(&current).unwrap();
    assert_eq!(record["reset_credit_also_on_expiry"], false);
    assert_eq!(
        record["refresh_margin_seconds"],
        current.values.refresh_margin_seconds
    );
    assert_eq!(
        serde_json::from_value::<RuntimeSettings>(record.clone()).unwrap(),
        current
    );
    record["unexpected_setting"] = json!(true);
    assert!(serde_json::from_value::<RuntimeSettings>(record).is_err());

    let command = ReplaceRuntimeSettings::from(current);
    let mut wire = serde_json::to_value(&command).unwrap();
    assert_eq!(
        wire["refresh_margin_seconds"],
        command.values.refresh_margin_seconds
    );
    assert_eq!(
        serde_json::from_value::<ReplaceRuntimeSettings>(wire.clone()).unwrap(),
        command
    );
    for field in [
        "openai_request_settings",
        "reset_credit_on_low_weekly_quota",
        "reset_credit_also_on_expiry",
    ] {
        let mut incomplete = wire.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<ReplaceRuntimeSettings>(incomplete.clone()).is_err());
        incomplete[field] = Value::Null;
        assert!(serde_json::from_value::<ReplaceRuntimeSettings>(incomplete).is_err());
    }
    wire["unexpected_setting"] = json!(true);
    assert!(serde_json::from_value::<ReplaceRuntimeSettings>(wire).is_err());
}

#[tokio::test]
async fn settings_get_should_preserve_global_model_mappings() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .expect("settings response");
    let data = response_json(response).await["data"].clone();

    assert_eq!(
        (
            data["modelMappings"]["coding-default"].as_str(),
            data["modelMappings"]["grok-latest"].as_str(),
            data["rotationStrategy"].as_str()
        ),
        (Some("gpt-5.4"), Some("grok-4.5"), Some("smart"))
    );
}

#[tokio::test]
async fn settings_post_should_replace_global_model_mappings() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(update_body()),
        ))
        .await
        .expect("settings update response");
    let data = response_json(response).await["data"].clone();

    assert_eq!(data["configRevision"], 8);
    assert_eq!(data["modelMappings"]["gpt-5.4"], "gpt-5.5");
    assert_eq!(data["modelMappings"]["grok-latest"], "grok-4.5");
}

#[tokio::test]
async fn native_settings_replace_only_visible_mappings_and_keep_plugin_alias_chains() {
    use gateway_admin::model::settings::ReplaceRuntimeSettings;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let services = fixture.services.public_services();
    let mut command =
        ReplaceRuntimeSettings::from(fixture.services.settings().load().await.unwrap());
    let mut reserved = json!({
        "team": "p-team/实验室/chat",
        "team-short": "team",
        "P-disabled/old": "retired",
        "other": "P-disabled/old"
    });
    // 不能因为链长超过执行时的映射深度就允许原生页面覆盖中间项
    let mut previous = "team-short".to_owned();
    for index in 0..24 {
        let alias = format!("link-{index}");
        reserved[&alias] = json!(previous);
        previous = alias;
    }
    let visible = json!({
        "coding-default": "gpt-5.4",
        "provider/model": "p-model",
        "cycle-a": "cycle-b",
        "cycle-b": "cycle-a"
    });
    command.model_mappings = serde_json::from_value(reserved.clone()).unwrap();
    command.model_mappings.extend(
        serde_json::from_value::<gateway_admin::model::settings::ModelMappings>(visible.clone())
            .unwrap(),
    );
    let published = services
        .call(
            "settings.replace",
            json!([{"actor":"system", "request_id":"publish-models"}, command]),
        )
        .await
        .unwrap();
    assert_eq!(published["model_mappings"]["link-23"], "link-22");

    let app = app(fixture.state());
    // SDK 已发布新版，旧草稿与提前猜测的版本均不能替换它
    let revision = published["config_revision"].as_u64().unwrap();
    for outdated in [revision - 1, revision + 1] {
        let mut draft = update_body();
        draft["configRevision"] = json!(outdated);
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(draft),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    assert_eq!(
        services.call("settings.load", Value::Null).await.unwrap(),
        published
    );
    let loaded = response_json(
        app.clone()
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(loaded["data"]["modelMappings"], visible);
    let mut body = update_body();
    body["configRevision"] = loaded["data"]["configRevision"].clone();
    for mappings in [json!({"new-alias":"gpt-5.5"}), json!({})] {
        body["modelMappings"] = mappings.clone();
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data = response_json(response).await;
        assert_eq!(data["data"]["modelMappings"], mappings);
        body["configRevision"] = data["data"]["configRevision"].clone();
        let full = services.call("settings.load", Value::Null).await.unwrap();
        let mut expected = reserved.clone();
        expected
            .as_object_mut()
            .unwrap()
            .extend(mappings.as_object().unwrap().clone());
        assert_eq!(full["model_mappings"], expected);
    }
}

#[tokio::test]
async fn native_settings_cannot_claim_hidden_names_or_modify_reserved_profiles() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let original = {
        let mut settings = fixture.settings.settings.lock().unwrap();
        settings.model_mappings = serde_json::from_value(json!({
            "chat": "p-team/chat", "assistant": "chat"
        }))
        .unwrap();
        settings.values.provider_settings =
            serde_json::from_value(json!({"p-team":{"enabled":true}})).unwrap();
        settings.request_profiles =
            serde_json::from_value(json!({"p-team":{"preset":"private"}})).unwrap();
        settings.clone()
    };
    let app = app(fixture.state());
    let loaded = response_json(
        app.clone()
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap(),
    )
    .await;
    for field in [
        "modelMappings",
        "providerSettings",
        "providerRequestProfiles",
    ] {
        assert_eq!(loaded["data"][field], json!({}));
    }
    let full = (0..512)
        .map(|index| (format!("alias-{index}"), json!("model")))
        .collect::<serde_json::Map<_, _>>();
    for (field, value) in [
        ("modelMappings", json!({"P-new/chat": "gpt-5.4"})),
        ("modelMappings", json!({"new": "p-missing/chat"})),
        ("modelMappings", json!({"chat":"gpt-5.4"})),
        ("modelMappings", json!({"assistant":"gpt-5.4"})),
        ("modelMappings", json!({"new":"assistant"})),
        ("modelMappings", Value::Object(full)),
        ("providerSettings", json!({"p-team":{"enabled":false}})),
        ("providerRequestProfiles", json!({"p-team":null})),
    ] {
        let mut body = update_body();
        body[field] = value;
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(*fixture.settings.settings.lock().unwrap(), original);
    }
    let saved = response_json(
        app.oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(update_body()),
        ))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(saved["data"]["providerSettings"], json!({}));
    assert_eq!(saved["data"]["providerRequestProfiles"], json!({}));
    let complete = fixture
        .services
        .public_services()
        .call("settings.load", Value::Null)
        .await
        .unwrap();
    assert_eq!(complete["provider_settings"]["p-team"]["enabled"], true);
    assert_eq!(complete["request_profiles"]["p-team"]["preset"], "private");
}

#[tokio::test]
async fn client_downloads_should_return_validated_direct_links() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(request(
            Method::GET,
            "/api/admin/settings/client-downloads/codex-desktop/windows?refresh=true",
            None,
        ))
        .await
        .expect("client downloads response");

    assert_eq!(response.status(), StatusCode::OK);
    let data = response_json(response).await["data"].clone();
    assert_eq!(data["packages"][0]["architecture"], "x64");
    assert_eq!(data["packages"][0]["source"], "microsoft_store");
    assert_eq!(data["packages"][0]["version"], "26.825.6671.0");
    assert!(
        data["packages"][0]["downloadUrl"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://dl.delivery.mp.microsoft.com/"))
    );
}

#[test]
fn settings_request_should_reject_invalid_model_mapping_name() {
    let mut body = update_body();
    body["modelMappings"] = json!({ "\0": "gpt-5.5" });
    let request: UpdateRuntimeSettingsRequest =
        serde_json::from_value(body).expect("decode settings");

    assert_eq!(request.validate().unwrap_err().field(), "modelMappings");
}

#[tokio::test]
async fn settings_should_require_admin_auth() {
    let fixture = AdminTestFixture::new().await;
    let response = app(fixture.state())
        .oneshot(
            Request::builder()
                .uri("/api/admin/settings")
                .header("x-request-id", "req_unauthorized")
                .body(Body::empty())
                .expect("unauthorized request"),
        )
        .await
        .expect("unauthorized response");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_key_should_return_secret_only_on_regenerate() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/admin-api-key/regenerate",
            None,
        ))
        .await
        .expect("regenerate response");
    let data = response_json(response).await["data"].clone();

    assert!(
        data["key"]
            .as_str()
            .is_some_and(|key| key.starts_with("admin-") && key.len() == 70)
    );
}

#[tokio::test]
async fn admin_key_delete_should_use_fixed_post_path() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    fixture.settings.set_api_key("admin-valid-test-key");
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/admin-api-key/delete",
            None,
        ))
        .await
        .expect("delete response");

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn settings_should_accept_admin_api_key_header() {
    let fixture = AdminTestFixture::new().await;
    let key = format!("admin-{}", "a".repeat(64));
    fixture.auth.set_api_key(&key);
    let response = app(fixture.state())
        .oneshot(
            Request::builder()
                .uri("/api/admin/settings")
                .header("x-api-key", key)
                .header("x-request-id", "req_api_key")
                .body(Body::empty())
                .expect("api key request"),
        )
        .await
        .expect("api key response");

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn admin_auth_should_accept_a_configured_request_id_header_name() {
    use axum::http::HeaderName;
    use tower_http::request_id::{MakeRequestUuid, SetRequestIdLayer};

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let custom = HeaderName::from_static("x-trace-id");
    let app = app(fixture.state()).layer(SetRequestIdLayer::new(custom, MakeRequestUuid));
    let unlabelled = Request::builder()
        .method(Method::GET)
        .uri("/api/admin/settings")
        .header(header::COOKIE, "cpr_session=valid-session")
        .body(Body::empty())
        .expect("build settings request");

    let response = app.oneshot(unlabelled).await.expect("settings response");

    assert_eq!(response.status(), StatusCode::OK);
}

#[test]
fn concurrency_queue_fields_validate_bounds_and_accept_disabled_queues() {
    for (field, invalid) in [
        ("maxWaitingPerKey", 1001),
        ("maxWaitingPerAccount", 1001),
        ("keyQueueTimeoutSeconds", 0),
        ("accountQueueTimeoutSeconds", 0),
        ("keyQueueTimeoutSeconds", 121),
        ("accountQueueTimeoutSeconds", 121),
    ] {
        let mut body = update_body();
        body[field] = json!(invalid);
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        assert_eq!(request.validate().unwrap_err().field(), field);
    }
    let mut body = update_body();
    body["maxWaitingPerKey"] = json!(0);
    body["maxWaitingPerAccount"] = json!(1000);
    body["accountQueueTimeoutSeconds"] = json!(120);
    serde_json::from_value::<UpdateRuntimeSettingsRequest>(body)
        .unwrap()
        .validate()
        .unwrap();
}

#[tokio::test]
async fn request_location_should_normalize_toggle_and_round_trip() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    body["requestLocationEnabled"] = json!(true);
    body["requestLocation"] =
        json!({"country":"JP", "region":" Tokyo ", "city":" Tokyo ", "timezone":"Asia/Tokyo"});
    let expected =
        json!({"country":"JP", "region":"Tokyo", "city":"Tokyo", "timezone":"Asia/Tokyo"});
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["data"]["requestLocation"],
        expected
    );
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    let data = response_json(response).await["data"].clone();
    assert_eq!(data["requestLocation"], expected);
    let mut revision = data["configRevision"].clone();
    for enabled in [false, true] {
        let mut body = update_body();
        body["configRevision"] = revision.clone();
        body["requestLocationEnabled"] = json!(enabled);
        body["requestLocation"] = expected.clone();
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app(fixture.state())
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap();
        let data = response_json(response).await["data"].clone();
        revision = data["configRevision"].clone();
        assert_eq!(data["requestLocationEnabled"], json!(enabled));
        assert_eq!(data["requestLocation"], expected);
    }
}

#[tokio::test]
async fn request_location_should_reject_invalid_or_missing_fields_without_replacing_settings() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let original = update_body()["requestLocation"].clone();
    // JSON 结构或时区解析失败由 Axum 返回 422，业务校验失败返回 400
    let mut invalid = vec![
        (Value::Null, StatusCode::UNPROCESSABLE_ENTITY),
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({"timezone":"Asia/Tokyo"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (field, value, status) in [
        ("country", "USA", StatusCode::BAD_REQUEST),
        ("country", "us", StatusCode::BAD_REQUEST),
        ("city", "", StatusCode::BAD_REQUEST),
        ("region", "\nTokyo", StatusCode::BAD_REQUEST),
        (
            "timezone",
            "Not/A_Timezone",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut location = original.clone();
        location[field] = json!(value);
        invalid.push((location, status));
    }
    for (location, expected_status) in invalid {
        let mut body = update_body();
        body["requestLocation"] = location;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status);
    }
    let mut body = update_body();
    body.as_object_mut().unwrap().remove("requestLocation");
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await["data"]["requestLocation"],
        original
    );
}

#[test]
fn decompression_setting_should_reject_invalid_values() {
    let field = "responsesMaxDecompressedBodyBytes";
    for invalid in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!(u64::MAX),
        Value::Null,
    ] {
        let mut body = update_body();
        body[field] = invalid;
        if let Ok(request) = serde_json::from_value::<UpdateRuntimeSettingsRequest>(body) {
            assert_eq!(request.validate().unwrap_err().field(), field);
        }
    }
    let mut body = update_body();
    body.as_object_mut().unwrap().remove(field);
    assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err());
}

#[tokio::test]
async fn settings_update_rejects_incomplete_and_unknown_fields_without_writing() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = app(fixture.state());
    let initial = fixture.settings.settings.lock().unwrap().clone();
    let baseline = update_body();
    serde_json::from_value::<UpdateRuntimeSettingsRequest>(baseline.clone()).unwrap();
    let mut invalid = Vec::new();
    for field in [
        "refreshMarginSeconds",
        "requireCodexClient",
        "codexPrivacyPolicy",
        "accountErrorProtection",
        "sessionErrorProtection",
    ] {
        let mut missing = baseline.clone();
        missing.as_object_mut().unwrap().remove(field).unwrap();
        invalid.push(("missing", field, missing));
    }
    for field in [
        "",
        "/codexPrivacyPolicy",
        "/accountErrorProtection",
        "/sessionErrorProtection",
    ] {
        let mut unknown = baseline.clone();
        unknown.pointer_mut(field).unwrap()["unknownField"] = json!(true);
        invalid.push(("unknown", field, unknown));
    }
    for (case, field, body) in invalid {
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{case} field at {field}"
        );
        assert_eq!(*fixture.settings.settings.lock().unwrap(), initial);
    }
}

#[tokio::test]
async fn global_profiles_map_only_updates_submitted_providers() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    {
        let mut settings = fixture.settings.settings.lock().unwrap();
        settings.request_profiles = serde_json::from_value(json!({
            "openai":{"preset":"desktop"}, "xai":{"versionMode":"latest"}
        }))
        .unwrap();
    }
    let mut body = update_body();
    body["providerRequestProfiles"] = json!({"xai":null});
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = response_json(response).await;
    assert_eq!(
        saved["data"]["providerRequestProfiles"],
        json!({"openai":{"preset":"desktop"}})
    );
}

#[tokio::test]
async fn saving_shared_settings_preserves_unchanged_platform_settings() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let saved = json!({"plugin.fixture":{"enabled":false}});
    fixture
        .settings
        .settings
        .lock()
        .unwrap()
        .values
        .provider_settings = serde_json::from_value(saved.clone()).unwrap();
    let mut update = update_body();
    update["providerSettings"] = saved.clone();
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(update),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["data"]["providerSettings"],
        saved
    );
}

#[tokio::test]
async fn settings_update_rejects_unregistered_providers_and_unsupported_settings() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    body["providerRequestProfiles"] = json!({
        "plugin.unknown":{"preset":"new"}
    });

    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body.clone()),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    for settings in [
        json!({"plugin.unknown":{}}),
        json!({"openai":{"unexpected":true}}),
    ] {
        let mut update = update_body();
        update["providerSettings"] = settings;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(update),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    body["providerRequestProfiles"] = json!({"plugin.unknown":null});
    let response = app(fixture.state())
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

fn custom_pricing() -> Value {
    json!({"multiplierBps":12500,"bands":{"standard":{"input":"3","output":"12","cacheRead":"0","cacheWrite":"0"}}})
}

fn seed_plugin_pricing(fixture: &AdminTestFixture) -> gateway_admin::model::pricing::StoredPricing {
    let mut pricing = fixture.settings.pricing.lock().unwrap();
    pricing.overrides =
        serde_json::from_value(json!({"p-team":{"gpt-5.4":custom_pricing()}})).unwrap();
    pricing.synced = pricing.overrides.clone();
    pricing.clone()
}

#[tokio::test]
async fn pricing_routes_keep_manual_overrides_during_sync_and_reset_to_source() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let plugin = seed_plugin_pricing(&fixture);
    let app = app(fixture.state());
    let response = app.clone().oneshot(request(Method::POST, "/api/admin/settings/pricing/update", Some(json!({
        "provider":"openai", "models":["gpt-5.4"], "change":{"action":"replace", "pricing":custom_pricing()}
    })))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let preview = response_json(
        app.clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/sync/preview",
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    let approved = preview["data"].clone();
    assert!(approved["prices"].get("p-team").is_none());
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/sync",
            Some(json!({"preview": approved, "models": {"openai": ["gpt-5.4"]}})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response_json(
        app.clone()
            .oneshot(request(Method::GET, "/api/admin/settings/pricing", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        result["data"]["overrides"]["openai"]["gpt-5.4"],
        custom_pricing()
    );
    assert_eq!(
        result["data"]["synced"]["openai"]["gpt-5.4"]["bands"]["standard"]["input"],
        "2.5"
    );
    assert_eq!(
        result["data"]["supportedBands"]["openai"],
        json!(["standard"])
    );
    assert!(result["data"]["syncedAt"].is_string());
    for _ in 0..2 {
        let response = app.clone().oneshot(request(Method::POST, "/api/admin/settings/pricing/update", Some(json!({
            "provider":"openai", "models":["gpt-5.4"], "change":{"action":"multiplier", "multiplierBps":20000}
        })))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let result = response_json(
        app.clone()
            .oneshot(request(Method::GET, "/api/admin/settings/pricing", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        result["data"]["overrides"]["openai"]["gpt-5.4"]["multiplierBps"],
        20000
    );
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/update",
            Some(json!({
                "provider":"openai", "models":["gpt-5.4"], "change":{"action":"reset"}
            })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = response_json(
        app.oneshot(request(Method::GET, "/api/admin/settings/pricing", None))
            .await
            .unwrap(),
    )
    .await;
    assert!(result["data"]["overrides"]["openai"]["gpt-5.4"].is_null());
    assert!(result["data"]["synced"]["openai"]["gpt-5.4"].is_object());
    for layer in ["defaults", "supportedBands", "synced", "overrides"] {
        assert!(result["data"][layer].get("p-team").is_none(), "{layer}");
    }
    // 原生接口只管理内置平台，插件公开服务仍可读取同名实际型号的两层价目
    let complete = fixture
        .services
        .public_services()
        .call("settings.pricing", Value::Null)
        .await
        .unwrap();
    assert_eq!(
        complete["overrides"]["p-team"],
        json!(plugin.overrides["p-team"])
    );
    assert_eq!(complete["synced"]["p-team"], json!(plugin.synced["p-team"]));
    assert_eq!(
        complete["synced"]["openai"],
        result["data"]["synced"]["openai"]
    );
}

#[tokio::test]
async fn pricing_delete_rejects_builtin_models_even_with_overrides_without_partial_writes() {
    for overridden in [false, true] {
        let fixture = AdminTestFixture::new().await;
        fixture.auth.insert_session("valid-session");
        let app = app(fixture.state());
        {
            let mut stored = fixture.settings.pricing.lock().unwrap();
            stored.synced = serde_json::from_value(json!({
                "openai": {"builtin-model": custom_pricing(), "custom-model": custom_pricing()}
            }))
            .unwrap();
            if overridden {
                stored.overrides = stored.synced.clone();
            }
        }
        let before = fixture.settings.pricing.lock().unwrap().clone();
        let revision = fixture.settings.settings.lock().unwrap().config_revision;
        for models in [
            json!(["builtin-model"]),
            json!(["custom-model", "builtin-model"]),
        ] {
            let response = app
                .clone()
                .oneshot(request(
                    Method::POST,
                    "/api/admin/settings/pricing/update",
                    Some(
                        json!({"provider":"openai", "models":models, "change":{"action":"delete"}}),
                    ),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(*fixture.settings.pricing.lock().unwrap(), before);
            assert_eq!(
                fixture.settings.settings.lock().unwrap().config_revision,
                revision
            );
        }
    }
}

#[tokio::test]
async fn pricing_delete_removes_selected_nonbuiltin_models_from_both_layers() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let app = app(fixture.state());
    {
        let mut stored = fixture.settings.pricing.lock().unwrap();
        stored.synced = serde_json::from_value(json!({
            "openai": {"shared":custom_pricing(), "synced-only":custom_pricing(), "untouched":custom_pricing()},
            "xai": {"shared":custom_pricing()}
        })).unwrap();
        stored.overrides = serde_json::from_value(json!({
            "openai": {"shared":custom_pricing(), "custom-only":custom_pricing(), "untouched":custom_pricing()},
            "xai": {"shared":custom_pricing()}
        })).unwrap();
    }
    for _ in 0..2 {
        let response = app.clone().oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/update",
            Some(json!({
                "provider":"openai", "models":["shared", "synced-only", "custom-only"], "change":{"action":"delete"}
            })),
        )).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let result = response_json(
        app.oneshot(request(Method::GET, "/api/admin/settings/pricing", None))
            .await
            .unwrap(),
    )
    .await;
    let expected =
        json!({"openai":{"untouched":custom_pricing()},"xai":{"shared":custom_pricing()}});
    assert_eq!(result["data"]["overrides"], expected);
    assert_eq!(result["data"]["synced"], expected);
    assert!(result["data"]["defaults"]["openai"]["builtin-model"].is_object());
}

#[tokio::test]
async fn pricing_rejects_invalid_edits_and_tampered_sync_without_writes() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let before = seed_plugin_pricing(&fixture);
    let app = app(fixture.state());
    for body in [
        json!({"provider":"unknown","models":["model"],"change":{"action":"reset"}}),
        json!({"provider":"p-team","models":["gpt-5.4"],"change":{"action":"replace","pricing":custom_pricing()}}),
        json!({"provider":"p-team","models":["gpt-5.4"],"change":{"action":"multiplier","multiplierBps":12000}}),
        json!({"provider":"p-team","models":["gpt-5.4"],"change":{"action":"reset"}}),
        json!({"provider":"p-team","models":["gpt-5.4"],"change":{"action":"delete"}}),
        // 仅插件拥有此型号的标准价，不能用来批准内置平台的倍率
        json!({"provider":"openai","models":["gpt-5.4"],"change":{"action":"multiplier","multiplierBps":12000}}),
        json!({"provider":"openai","models":[],"change":{"action":"reset"}}),
        json!({"provider":"openai","models":["bad model"],"change":{"action":"reset"}}),
        json!({"provider":"openai","models":["model"],"change":{"action":"multiplier","multiplierBps":1_000_001}}),
        json!({"provider":"openai","models":["model"],"change":{"action":"replace","pricing":{"multiplierBps":10000,"bands":{}}}}),
    ] {
        let scenario = body.to_string();
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{scenario}");
    }
    // JSON 合同错误沿用 AdminJson 的 422，业务校验错误为 400
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/update",
            Some(json!({
                "provider":"openai","models":["model"],"change":{"action":"reset","extra":true}
            })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/sync",
            Some(json!({"preview":{"prices":{},"skipped":[]},"models":{"openai":["gpt-5.4"]}})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let result = response_json(
        app.oneshot(request(Method::GET, "/api/admin/settings/pricing", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(result["data"]["overrides"], json!({}));
    assert_eq!(result["data"]["synced"], json!({}));
    assert_eq!(*fixture.settings.pricing.lock().unwrap(), before);
}

#[tokio::test]
async fn pricing_sync_only_updates_selected_provider_models() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let old = custom_pricing();
    {
        let mut pricing = fixture.settings.pricing.lock().unwrap();
        pricing.synced = serde_json::from_value(json!({
            "openai": {"gpt-5.4": old, "untouched": old},
            "xai": {"gpt-5.4": old}
        }))
        .unwrap();
        pricing.overrides = serde_json::from_value(json!({"openai": {"gpt-5.4": old}})).unwrap();
    }
    let app = app(fixture.state());
    let preview = response_json(
        app.clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/sync/preview",
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    let response = app
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/sync",
            Some(json!({"preview": preview["data"], "models": {"openai": ["gpt-5.4"]}})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let pricing = fixture.settings.pricing.lock().unwrap();
    assert_eq!(
        serde_json::to_value(&pricing.synced).unwrap(),
        json!({
            "openai": {"gpt-5.4": preview["data"]["prices"]["openai"]["gpt-5.4"], "untouched": old},
            "xai": {"gpt-5.4": old}
        })
    );
    assert_eq!(
        serde_json::to_value(&pricing.overrides).unwrap(),
        json!({"openai": {"gpt-5.4": old}})
    );
}

#[tokio::test]
async fn pricing_sync_removes_only_selected_retired_source_prices() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    {
        let mut pricing = fixture.settings.pricing.lock().unwrap();
        pricing.synced = serde_json::from_value(json!({
            "openai": {"retired": custom_pricing(), "untouched": custom_pricing()}
        }))
        .unwrap();
    }
    let app = app(fixture.state());
    let preview = response_json(
        app.clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/sync/preview",
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    let response = app
        .oneshot(request(
            Method::POST,
            "/api/admin/settings/pricing/sync",
            Some(json!({"preview": preview["data"], "models": {"openai": ["retired"]}})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let pricing = fixture.settings.pricing.lock().unwrap();
    assert_eq!(
        serde_json::to_value(&pricing.synced).unwrap(),
        json!({
            "openai": {"untouched": custom_pricing()}
        })
    );
}

#[tokio::test]
async fn pricing_sync_rejects_empty_unknown_or_oversized_selections_without_writes() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let before = seed_plugin_pricing(&fixture);
    let app = app(fixture.state());
    let preview = response_json(
        app.clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/sync/preview",
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    for models in [
        json!({}),
        json!({"openai": []}),
        json!({"unknown": ["gpt-5.4"]}),
        json!({"openai": ["gpt-5.4"], "p-team": ["gpt-5.4"]}),
        json!({"openai": ["gpt-5.4", "missing"]}),
        json!({"openai": ["gpt-5.4"], "xai": []}),
        json!({"openai": (0..10_001).map(|index| format!("model-{index}")).collect::<Vec<_>>()}),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/pricing/sync",
                Some(json!({"preview": preview["data"], "models": models})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(*fixture.settings.pricing.lock().unwrap(), before);
}

#[tokio::test]
async fn pricing_endpoints_require_administrator_authentication() {
    let fixture = AdminTestFixture::new().await;
    let app = app(fixture.state());
    for (method, path, body) in [
        (Method::GET, "/api/admin/settings/pricing", None),
        (
            Method::POST,
            "/api/admin/settings/pricing/update",
            Some(json!({"provider":"openai","models":["model"],"change":{"action":"reset"}})),
        ),
        (
            Method::POST,
            "/api/admin/settings/pricing/sync/preview",
            None,
        ),
        (
            Method::POST,
            "/api/admin/settings/pricing/sync",
            Some(json!({"preview":{"prices":{},"skipped":[]},"models":{"openai":["gpt-5.4"]}})),
        ),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(method, path, body))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
}

#[tokio::test]
async fn runtime_settings_reject_incomplete_and_stale_replacements() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let read = || app(fixture.state()).oneshot(request(Method::GET, "/api/admin/settings", None));
    let save = |body| {
        app(fixture.state()).oneshot(request(
            Method::POST,
            "/api/admin/settings/update",
            Some(body),
        ))
    };
    let initial = response_json(read().await.unwrap()).await["data"].clone();
    assert_eq!(initial["resetCreditAlsoOnExpiry"], false);
    assert_eq!(
        initial["openaiRequestSettings"]["correlationScope"],
        "client_account"
    );
    assert_eq!(
        initial["openaiRequestSettings"]["oauthGuardianReviewModel"],
        true
    );
    assert_eq!(
        initial["openaiRequestSettings"]["requestCountry"],
        json!({"mode":"default"})
    );
    let mut body = update_body();
    body["configRevision"] = initial["configRevision"].clone();
    body["openaiRequestSettings"]["oauthGuardianReviewModel"] = json!(false);
    body["openaiRequestSettings"]["correlationScope"] = json!("client_key");
    body["openaiRequestSettings"]["requestCountry"] = json!({"mode":"custom","country":"CA"});
    body["openaiRequestSettings"]["residency"] = json!("us");
    body["openaiRequestSettings"]["accountRoutingOverride"] = json!("us_cr");
    body["resetCreditOnLowWeeklyQuota"] = json!(true);
    body["resetCreditAlsoOnExpiry"] = json!(true);
    let response = save(body.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = response_json(response).await["data"].clone();
    assert_eq!(saved["resetCreditOnLowWeeklyQuota"], true);
    assert_eq!(saved["resetCreditAlsoOnExpiry"], true);
    assert_eq!(
        saved["openaiRequestSettings"],
        body["openaiRequestSettings"]
    );

    for field in [
        "openaiRequestSettings",
        "resetCreditOnLowWeeklyQuota",
        "resetCreditAlsoOnExpiry",
    ] {
        let mut incomplete = update_body();
        incomplete["configRevision"] = saved["configRevision"].clone();
        incomplete.as_object_mut().unwrap().remove(field).unwrap();
        assert_eq!(
            save(incomplete.clone()).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        incomplete[field] = Value::Null;
        assert_eq!(
            save(incomplete).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    body["refreshMarginSeconds"] = json!(9999);
    body["openaiRequestSettings"]["oauthGuardianReviewModel"] = json!(true);
    body["openaiRequestSettings"]["correlationScope"] = json!("client_account");
    body["openaiRequestSettings"]["requestCountry"] = json!({"mode":"passthrough"});
    body["openaiRequestSettings"]["residency"] = Value::Null;
    body["openaiRequestSettings"]["accountRoutingOverride"] = Value::Null;
    assert_eq!(
        save(body.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let current = response_json(read().await.unwrap()).await["data"].clone();
    assert_eq!(current, saved);
    body["configRevision"] = current["configRevision"].clone();
    let response = save(body).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let changed = response_json(response).await["data"].clone();
    assert_eq!(changed["refreshMarginSeconds"], 9999);
    assert_eq!(
        changed["openaiRequestSettings"],
        json!({"requestCountry":{"mode":"passthrough"},"correlationScope":"client_account","oauthGuardianReviewModel":true,"residency":null,"accountRoutingOverride":null})
    );
}

#[test]
fn openai_request_settings_validate_modes_and_country_codes() {
    for invalid in [json!(null), json!("unknown"), json!(true)] {
        let mut body = update_body();
        body["openaiRequestSettings"]["correlationScope"] = invalid;
        assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err());
    }
    for invalid in [
        json!(null),
        json!({"mode":"custom"}),
        json!({"mode":"custom","country":"ca"}),
        json!({"mode":"custom","country":"USA"}),
        json!({"mode":"custom","country":"国"}),
        json!({"mode":"follow_location","country":"CA"}),
        json!({"mode":"passthrough","country":"CA"}),
        json!({"mode":"default","country":"CA"}),
        json!({"mode":"unknown"}),
    ] {
        let mut body = update_body();
        body["openaiRequestSettings"]["requestCountry"] = invalid.clone();
        if let Ok(request) = serde_json::from_value::<UpdateRuntimeSettingsRequest>(body) {
            assert!(request.validate().is_err(), "{invalid}");
        }
    }
    for invalid in [json!(null), json!("true"), json!(1)] {
        let mut body = update_body();
        body["openaiRequestSettings"]["oauthGuardianReviewModel"] = invalid;
        assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err());
    }
}

#[tokio::test]
async fn guardian_reservation_round_trips_and_rejects_invalid_values() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(request(Method::GET, "/api/admin/settings", None))
        .await
        .unwrap();
    let mut revision = response_json(response).await["data"]["configRevision"].clone();
    for reserved in [1_u32, u32::MAX, 0] {
        let mut body = update_body();
        body["configRevision"] = revision;
        body["openaiGuardianReservedConcurrency"] = json!(reserved);
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["data"]["openaiGuardianReservedConcurrency"],
            reserved
        );
        let response = app(fixture.state())
            .oneshot(request(Method::GET, "/api/admin/settings", None))
            .await
            .unwrap();
        let data = response_json(response).await["data"].clone();
        revision = data["configRevision"].clone();
        assert_eq!(data["openaiGuardianReservedConcurrency"], reserved);
    }
    for invalid in [json!(-1), json!(1.5), json!(4294967296_u64)] {
        let mut body = update_body();
        body["openaiGuardianReservedConcurrency"] = invalid;
        assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err());
    }
    let mut omitted = update_body();
    omitted
        .as_object_mut()
        .unwrap()
        .remove("openaiGuardianReservedConcurrency");
    assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(omitted).is_err());
}

#[tokio::test]
async fn account_affinity_and_retry_limits_round_trip_and_reject_invalid_values() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let mut body = update_body();
    for (mode, rotations, retries, ttl, action, delays) in [
        ("strict", 0, 31, 1, "return_error", vec![231; 40]),
        (
            "preferred",
            3,
            2,
            24,
            "retry_same_account",
            vec![0, 121, 121, 2121, u32::MAX],
        ),
        ("strict", 31, 0, 720, "switch_account", vec![]),
    ] {
        body["maxSameAccountRetries"] = json!(retries);
        body["overloadWaitAction"] = json!(action);
        body["overloadRetryDelaysSeconds"] = json!(delays);
        body["accountAffinity"] = json!(mode);
        body["migrateSessionOnAccountLoss"] = json!(mode != "preferred");
        body["maxAccountRotations"] = json!(rotations);
        body["sessionAffinityTtlHours"] = json!(ttl);
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(body.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = response_json(response).await;
        assert_eq!(response["data"]["accountAffinity"], mode);
        assert_eq!(
            response["data"]["migrateSessionOnAccountLoss"],
            mode != "preferred"
        );
        assert_eq!(response["data"]["maxSameAccountRetries"], retries);
        assert_eq!(response["data"]["overloadWaitAction"], action);
        assert_eq!(
            response["data"]["overloadRetryDelaysSeconds"],
            json!(delays)
        );
        assert_eq!(response["data"]["maxAccountRotations"], rotations);
        assert_eq!(response["data"]["sessionAffinityTtlHours"], ttl);
        body["configRevision"] = response["data"]["configRevision"].clone();
    }
    let saved = fixture.settings.settings.lock().unwrap().clone();
    // 类型错误沿用 AdminJson 的 422，合法类型越界由字段校验返回 400
    for (field, value, expected_status) in [
        (
            "migrateSessionOnAccountLoss",
            json!("false"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "accountAffinity",
            json!("unknown"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "maxAccountRotations",
            json!(-1),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("maxSameAccountRetries", json!(32), StatusCode::BAD_REQUEST),
        (
            "overloadWaitAction",
            json!("unknown"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "overloadRetryDelaysSeconds",
            json!([-1]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "overloadRetryDelaysSeconds",
            json!(["abc"]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "overloadRetryDelaysSeconds",
            json!([1.5]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "maxSameAccountRetries",
            json!(-1),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "maxSameAccountRetries",
            json!(1.5),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("maxAccountRotations", json!(32), StatusCode::BAD_REQUEST),
        (
            "maxAccountRotations",
            json!(1.5),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("sessionAffinityTtlHours", json!(0), StatusCode::BAD_REQUEST),
        (
            "sessionAffinityTtlHours",
            json!(721),
            StatusCode::BAD_REQUEST,
        ),
        (
            "sessionAffinityTtlHours",
            json!(1.5),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut invalid = body.clone();
        invalid[field] = value;
        let response = app(fixture.state())
            .oneshot(request(
                Method::POST,
                "/api/admin/settings/update",
                Some(invalid),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status, "{field}");
    }
    assert_eq!(*fixture.settings.settings.lock().unwrap(), saved);
}

#[test]
fn reset_credit_lead_minutes_requires_an_integer_within_one_day() {
    for (value, valid) in [
        (0, false),
        (1, true),
        (10, true),
        (1440, true),
        (1441, false),
    ] {
        let mut body = update_body();
        body["resetCreditLeadMinutes"] = json!(value);
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        let result = request.validate();
        if valid {
            assert!(result.is_ok());
        } else {
            assert_eq!(result.unwrap_err().field(), "resetCreditLeadMinutes");
        }
    }
}

#[test]
fn reset_credit_weekly_threshold_accepts_unset_and_zero_to_one_hundred() {
    let mut omitted = update_body();
    omitted
        .as_object_mut()
        .unwrap()
        .remove("resetCreditMaxWeeklyRemainingPercent");
    let request: UpdateRuntimeSettingsRequest = serde_json::from_value(omitted).unwrap();
    request.validate().unwrap();
    assert!(
        request
            .values
            .reset_credit_max_weekly_remaining_percent
            .is_none()
    );
    assert!(!request.values.reset_credit_on_low_weekly_quota);
    assert!(!request.values.reset_credit_also_on_expiry);
    let mut invalid = update_body();
    invalid["resetCreditAlsoOnExpiry"] = json!(true);
    let request: UpdateRuntimeSettingsRequest = serde_json::from_value(invalid).unwrap();
    assert_eq!(
        request.validate().unwrap_err().field(),
        "resetCreditAlsoOnExpiry"
    );
    for value in [json!(null), json!(0), json!(70), json!(100)] {
        let mut body = update_body();
        body["resetCreditOnLowWeeklyQuota"] = json!(true);
        body["resetCreditMaxWeeklyRemainingPercent"] = value.clone();
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        request.validate().unwrap();
        assert!(request.values.reset_credit_on_low_weekly_quota);
        assert_eq!(
            serde_json::to_value(request.values.reset_credit_max_weekly_remaining_percent).unwrap(),
            value
        );
    }
    let mut body = update_body();
    body["resetCreditMaxWeeklyRemainingPercent"] = json!(101);
    let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
    assert_eq!(
        request.validate().unwrap_err().field(),
        "resetCreditMaxWeeklyRemainingPercent"
    );
    for value in [json!(-1), json!(70.5), json!("70")] {
        let mut body = update_body();
        body["resetCreditMaxWeeklyRemainingPercent"] = value;
        assert!(serde_json::from_value::<UpdateRuntimeSettingsRequest>(body).is_err());
    }
}

#[test]
fn openai_request_settings_validate_without_normalizing_values() {
    for value in [
        None,
        Some(""),
        Some("us"),
        Some("us_cr"),
        Some("custom-value"),
        Some(" US "),
    ] {
        let mut body = update_body();
        body["openaiRequestSettings"]["residency"] = json!(value);
        body["openaiRequestSettings"]["accountRoutingOverride"] = json!(value);
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        request.validate().unwrap();
        assert_eq!(
            request.values.openai_request_settings.residency.as_deref(),
            value
        );
    }
    for field in ["residency", "accountRoutingOverride"] {
        for value in ["us\r\nx-injected: true", "us\n", "\0", "国"] {
            let mut body = update_body();
            body["openaiRequestSettings"][field] = json!(value);
            let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
            assert!(request.validate().is_err());
        }
    }
}

#[test]
fn websocket_pool_settings_validate_numeric_boundaries() {
    for (field, values) in [
        (
            "maxAgeMs",
            vec![json!(0), json!(-1), json!(1.5), Value::Null],
        ),
        ("maxConnecting", vec![json!(0), json!(4294967296_u64)]),
        ("fastPathBudgetMs", vec![json!(0), json!(15001)]),
        ("idleTimeoutMs", vec![json!(0)]),
        ("streamIdleTimeoutMs", vec![json!(-1), json!("300000")]),
    ] {
        for value in values {
            let mut body = update_body();
            body["openaiWebsocketPool"][field] = value;
            let rejected = match serde_json::from_value::<UpdateRuntimeSettingsRequest>(body) {
                Ok(request) => request.validate().is_err(),
                Err(_) => true,
            };
            assert!(rejected, "invalid {field}");
        }
    }
    for budget in [1, 15000] {
        let mut body = update_body();
        body["openaiWebsocketPool"]["fastPathBudgetMs"] = json!(budget);
        body["openaiWebsocketPool"]["streamIdleTimeoutMs"] = json!(0);
        let request: UpdateRuntimeSettingsRequest = serde_json::from_value(body).unwrap();
        request.validate().unwrap();
    }
}
