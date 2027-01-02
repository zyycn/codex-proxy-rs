//! 验证运行设置的读写、数据库约束与快照发布

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};
use gateway_core::settings::OverloadWaitAction;
use gateway_store::postgres::{
    PgRuntimeSettingsRepository, RuntimeSettingsRepository, RuntimeSettingsUpdate,
};

use super::TestDatabase;

fn enabled_protection() -> gateway_core::account::AccountErrorProtection {
    serde_json::from_value(serde_json::json!({"enabled":true,"rules":[{"id":"custom","name":"自定义错误","conditions":[{"field":"code","operator":"equals","values":["custom_rejection"],"ignoreCase":false}]}],"threshold":12,"windowSeconds":600,"durationSeconds":7200,"probeEnabled":true,"probeModel":null})).unwrap()
}

pub(super) fn settings_with_margin(refresh_margin_seconds: u64) -> RuntimeSettingsUpdate {
    RuntimeSettingsUpdate {
        request_profile_updates: BTreeMap::new(),
        rotation_strategy: "smart".to_owned(),
        model_mappings: BTreeMap::from([
            ("gpt-5.4".to_owned(), "gpt-5.5".to_owned()),
            ("grok-latest".to_owned(), "grok-4.5".to_owned()),
        ]),
        values: gateway_admin::model::settings::RuntimeSettingsValues {
            provider_settings: Default::default(),
            openai_websocket_pool: Default::default(),
            openai_request_settings: Default::default(),
            codex_privacy_policy: Default::default(),
            request_location_enabled: false,
            request_location: Default::default(),
            refresh_margin_seconds,
            refresh_concurrency: 2,
            max_concurrent_per_account: 3,
            max_rpm_per_account: 0,
            max_waiting_per_key: 0,
            max_waiting_per_account: 0,
            key_queue_timeout_seconds: 30,
            account_queue_timeout_seconds: 30,
            switch_account_on_queue_failure: false,
            max_same_account_retries: 3,
            max_retry_after_seconds: 240,
            overload_wait_action: OverloadWaitAction::SwitchAccount,
            overload_retry_delays_seconds: vec![30, 60, 120],
            openai_guardian_reserved_concurrency: 0,
            account_affinity: gateway_core::account::AccountAffinity::Strict,
            migrate_session_on_account_loss: true,
            max_account_rotations: 3,
            session_affinity_ttl_hours: 24,
            responses_max_decompressed_body_bytes: 64 * 1024 * 1024,
            smart_scheduling: gateway_core::account::SmartSchedulingConfig::default(),
            quota_reset_window_weights: gateway_core::account::QuotaResetConfig::default(),
            require_codex_client: false,
            min_codex_desktop_version: None,
            min_codex_cli_version: None,
            usage_retention_days: 31,
            ops_event_retention_days: 30,
            audit_retention_days: 90,
            prompt_rewrite_rules: Vec::new(),
            session_error_protection: Default::default(),
            account_error_protection: enabled_protection(),
            account_warmup_enabled: false,
            account_warmup_cron: "0 8 * * *".to_owned(),
            account_warmup_model: None,
            reset_credit_lead_minutes: 10,
            reset_credit_on_low_weekly_quota: false,
            reset_credit_also_on_expiry: false,
            reset_credit_max_weekly_remaining_percent: None,
        },
    }
}

#[tokio::test]
async fn prompt_rewrite_order_and_scope_round_trip_into_the_runtime_snapshot() {
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("prompt_rewrite").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert!(before.values.prompt_rewrite_rules.is_empty());
    let expected = serde_json::json!([
        {"name":"客户端身份","providers":["antigravity","xai"],"matchMode":"prefix", "pattern":"example","replacement":"first"},
        {"name":"全局身份","providers":[],"matchMode":"prefix", "pattern":"example","replacement":"second"}
    ]);
    let mut update = settings_with_margin(300);
    update.values.prompt_rewrite_rules = serde_json::from_value(expected.clone()).unwrap();
    repository.update_runtime_settings(update).await.unwrap();
    let after = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        serde_json::to_value(after.values.prompt_rewrite_rules).unwrap(),
        expected
    );
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(snapshot.settings).unwrap()["prompt_rewrite_rules"],
        expected
    );
    database.close().await;
}

#[tokio::test]
async fn privacy_policy_defaults_off_and_round_trips_in_snapshot() {
    use gateway_core::settings::privacy::*;
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("privacy_policy").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        before.values.codex_privacy_policy,
        CodexPrivacyPolicy::default()
    );
    let mut update = settings_with_margin(300);
    update.values.codex_privacy_policy = CodexPrivacyPolicy {
        enabled: true,
        on_error: PrivacyFailureMode::RejectRequest,
        rules: vec![PrivacyRule {
            id: "remove-auth".into(),
            name: "配置者控制".into(),
            enabled: true,
            steps: vec![PrivacyStep {
                scope: PrivacyScope::RequestHeader,
                selector: "authorization".into(),
                action: PrivacyAction::RemoveField,
                pattern: None,
                replacement: String::new(),
                value: serde_json::Value::Null,
                replace_all: true,
                case_insensitive: false,
                multi_line: false,
            }],
        }],
    };
    let expected = update.values.codex_privacy_policy.clone();
    repository.update_runtime_settings(update).await.unwrap();
    let after = repository.load_runtime_settings().await.unwrap();
    assert_eq!(after.values.codex_privacy_policy, expected);
    assert!(after.config_revision > before.config_revision);
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(snapshot.settings).unwrap()["codex_privacy_policy"],
        serde_json::to_value(expected).unwrap()
    );
    database.close().await;
}

#[tokio::test]
async fn scheduling_settings_round_trip_publish_and_restore_database_defaults() {
    use gateway_core::account::{QuotaResetConfig, SmartSchedulingConfig};
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("smart_config").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        before.values.smart_scheduling,
        SmartSchedulingConfig::default()
    );
    let mut update = settings_with_margin(3600);
    let windows = QuotaResetConfig::new([0.0, 1.5, 0.0], 30).unwrap();
    update.values.quota_reset_window_weights = windows;
    let expected = serde_json::json!({
        "loadWeight": 0.0, "quotaWeight": 2.0, "healthWeight": 1.0, "latencyWeight": 0.5, "resetWeight": 1.2, "queueWeight": 2.3,
        "resetWindowWeights": {"fiveHour":2.0,"weekly":8.0,"monthly":0.0}
    });
    update.values.smart_scheduling = serde_json::from_value(expected.clone()).unwrap();
    repository.update_runtime_settings(update).await.unwrap();
    let reloaded = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        serde_json::to_value(reloaded.values.smart_scheduling).unwrap(),
        expected
    );
    assert_eq!(reloaded.values.quota_reset_window_weights, windows);
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let snapshot_values = serde_json::to_value(&snapshot.settings).unwrap();
    assert_eq!(snapshot_values["smart_scheduling"], expected);
    assert_eq!(
        snapshot_values["quota_reset_window_weights"],
        serde_json::to_value(windows).unwrap()
    );
    assert!(snapshot.config_revision > before.config_revision);
    sqlx::query(
        "update runtime_settings set smart_scheduling_json = default,
             quota_reset_window_weights_json = default where id = 1",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let restored = repository.load_runtime_settings().await.unwrap().values;
    assert_eq!(restored.smart_scheduling, SmartSchedulingConfig::default());
    assert_eq!(
        restored.quota_reset_window_weights,
        QuotaResetConfig::default()
    );
    database.close().await;
}

#[test]
fn runtime_settings_require_model_when_warmup_is_enabled() {
    let mut settings = settings_with_margin(3_600);
    settings.values.account_warmup_enabled = true;
    assert!(settings.validate().is_err());
}

#[tokio::test]
async fn provider_settings_replace_only_submitted_providers() {
    use gateway_core::provider_ports::ProviderRuntimePolicyPort;
    let Some(database) = TestDatabase::create("provider_settings").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let provider = gateway_core::routing::ProviderKind::new("antigravity").unwrap();
    assert!(
        repository
            .load_provider_settings(&provider)
            .await
            .unwrap()
            .is_none()
    );
    let settings = serde_json::from_value(serde_json::json!({"backgroundRefresh": false})).unwrap();
    let mut update = settings_with_margin(3600);
    update
        .values
        .provider_settings
        .insert(provider.clone(), settings);
    repository.update_runtime_settings(update).await.unwrap();
    repository
        .update_runtime_settings(settings_with_margin(7200))
        .await
        .unwrap();
    let saved = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        saved.values.provider_settings[&provider].expose_to_provider()["backgroundRefresh"],
        false
    );
    assert_eq!(
        repository
            .load_provider_settings(&provider)
            .await
            .unwrap()
            .as_ref(),
        saved.values.provider_settings.get(&provider)
    );
    database.close().await;
}

#[tokio::test]
async fn warmup_settings_round_trip_with_database_constraint() {
    let Some(database) = TestDatabase::create("warmup_settings").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let mut update = settings_with_margin(3_600);
    update.values.account_warmup_enabled = true;
    update.values.account_warmup_cron = "0 8,13 * * MON-FRI;59 10 * * *".to_owned();
    update.values.account_warmup_model = Some("test-model".to_owned());
    repository
        .update_runtime_settings(update)
        .await
        .expect("save warmup settings");

    let settings = repository
        .load_runtime_settings()
        .await
        .expect("load warmup settings");
    assert!(settings.values.account_warmup_enabled);
    assert_eq!(
        settings.values.account_warmup_cron,
        "0 8,13 * * MON-FRI;59 10 * * *"
    );
    assert_eq!(
        settings.values.account_warmup_model.as_deref(),
        Some("test-model")
    );

    let error = sqlx::query("update runtime_settings set account_warmup_model = null where id = 1")
        .execute(&database.pool)
        .await
        .expect_err("enabled warmup requires a model");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23514")
    );
    database.close().await;
}

#[tokio::test]
async fn unlimited_default_account_concurrency_round_trips_without_relaxing_other_limits() {
    let Some(database) = TestDatabase::create("unlimited_default_concurrency").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let mut update = settings_with_margin(3_600);
    update.values.max_concurrent_per_account = 0;
    repository
        .update_runtime_settings(update)
        .await
        .expect("persist unlimited default");
    let settings = repository
        .load_runtime_settings()
        .await
        .expect("read unlimited default");
    assert_eq!(settings.values.max_concurrent_per_account, 0);
    for statement in [
        "update runtime_settings set max_concurrent_per_account = -1 where id = 1",
        "update runtime_settings set refresh_concurrency = 0 where id = 1",
        "update runtime_settings set refresh_margin_seconds = 0 where id = 1",
    ] {
        let error = sqlx::query(statement)
            .execute(&database.pool)
            .await
            .expect_err("constraint must reject invalid setting");
        assert_eq!(
            error
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("23514"),
            "{statement}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn refresh_margin_defaults_apply_to_initial_settings_and_database_resets() {
    let Some(database) = TestDatabase::create("refresh_margin_default").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let settings = repository
        .load_runtime_settings()
        .await
        .expect("load settings");
    assert_eq!(settings.values.refresh_margin_seconds, 300);
    sqlx::query("update runtime_settings set refresh_margin_seconds = 1800 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("update runtime_settings set refresh_margin_seconds = default where id = 1")
        .execute(&database.pool)
        .await
        .expect("reset refresh margin to the database default");
    assert_eq!(
        repository
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .refresh_margin_seconds,
        300
    );
    database.close().await;
}

#[test]
fn runtime_settings_reject_invalid_model_mapping() {
    let mut settings = settings_with_margin(3_600);
    settings.validate().expect("valid runtime settings");
    settings.model_mappings = BTreeMap::from([("".to_owned(), "gpt-5.5".to_owned())]);
    assert!(settings.validate().is_err());
}

#[test]
fn runtime_settings_reject_out_of_range_error_protection() {
    use gateway_core::account::AccountErrorProtection;
    for protection in [
        AccountErrorProtection {
            threshold: 1,
            ..enabled_protection()
        },
        AccountErrorProtection {
            window_seconds: 59,
            ..enabled_protection()
        },
        AccountErrorProtection {
            duration_seconds: 299,
            ..enabled_protection()
        },
        AccountErrorProtection {
            probe_model: Some(" pad ".to_owned()),
            ..enabled_protection()
        },
    ] {
        let mut settings = settings_with_margin(3_600);
        settings.values.account_error_protection = protection;
        assert!(settings.validate().is_err());
    }
}

#[test]
fn runtime_settings_reject_non_semver_client_min() {
    let mut settings = settings_with_margin(3_600);
    settings.values.min_codex_cli_version = Some("v0.40.0".to_owned());
    assert!(settings.validate().is_err());
}

#[tokio::test]
async fn codex_client_requirement_and_minimum_versions_round_trip_into_the_snapshot() {
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("client_min_versions").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let mut update = settings_with_margin(3_600);
    assert!(
        !repository
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .require_codex_client
    );
    update.values.require_codex_client = true;
    update.values.min_codex_desktop_version = Some("26.825.6671".to_owned());
    update.values.min_codex_cli_version = Some("0.40.0".to_owned());

    repository
        .update_runtime_settings(update)
        .await
        .expect("update client min versions");
    let settings = repository
        .load_runtime_settings()
        .await
        .expect("load client min versions");

    assert!(settings.values.require_codex_client);
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert!(snapshot.settings.require_codex_client());
    assert_eq!(
        settings.values.min_codex_desktop_version.as_deref(),
        Some("26.825.6671")
    );
    assert_eq!(
        settings.values.min_codex_cli_version.as_deref(),
        Some("0.40.0")
    );
    database.close().await;
}

#[tokio::test]
async fn runtime_settings_preserve_account_refresh_schedules_and_retries() {
    let Some(database) = TestDatabase::create("refresh_margin").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    repository
        .update_runtime_settings(settings_with_margin(3_600))
        .await
        .unwrap();
    let expires_at = timestamp_micros(Utc::now() + TimeDelta::hours(2));
    let scheduled = "acct_refresh_scheduled";
    let retry = "acct_refresh_retry";
    insert_refreshable_account(
        &database.pool,
        scheduled,
        expires_at,
        expires_at - TimeDelta::hours(1),
    )
    .await;
    insert_refreshable_account(
        &database.pool,
        retry,
        expires_at,
        timestamp_micros(Utc::now() + TimeDelta::minutes(5)),
    )
    .await;
    let scheduled_before = account_refresh_facts(&database.pool, scheduled).await;
    let retry_before = account_refresh_facts(&database.pool, retry).await;

    for margin in [3_600, 1_800] {
        let mut update = settings_with_margin(margin);
        update.values.refresh_concurrency = 3;
        repository
            .update_runtime_settings(update)
            .await
            .expect("update runtime settings");
        assert_eq!(
            account_refresh_facts(&database.pool, scheduled).await,
            scheduled_before
        );
        assert_eq!(
            account_refresh_facts(&database.pool, retry).await,
            retry_before
        );
    }
    database.close().await;
}

async fn insert_refreshable_account(
    pool: &sqlx::PgPool,
    account_id: &str,
    expires_at: DateTime<Utc>,
    next_refresh_at: DateTime<Utc>,
) {
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, upstream_user_id, authentication_kind,
           provider_credentials_json, has_refresh_token, access_token_expires_at,
           next_refresh_at, credential_state, credential_observed_at, created_at, updated_at
         ) values ($1, 'openai', $1, $1, 'oauth', '{}'::jsonb, true, $2, $3,
                   'ready', now(), now(), now())",
    )
    .bind(account_id)
    .bind(expires_at)
    .bind(next_refresh_at)
    .execute(pool)
    .await
    .expect("insert refreshable account");
}

#[derive(Debug, PartialEq, Eq)]
struct AccountRefreshFacts {
    access_token_expires_at: DateTime<Utc>,
    next_refresh_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    credential_revision: i64,
}

async fn account_refresh_facts(pool: &sqlx::PgPool, account_id: &str) -> AccountRefreshFacts {
    let (access_token_expires_at, next_refresh_at, updated_at, credential_revision) =
        sqlx::query_as(
            "select access_token_expires_at, next_refresh_at, updated_at, credential_revision
         from provider_accounts
         where id = $1",
        )
        .bind(account_id)
        .fetch_one(pool)
        .await
        .expect("load account refresh facts");
    AccountRefreshFacts {
        access_token_expires_at,
        next_refresh_at,
        updated_at,
        credential_revision,
    }
}

fn timestamp_micros(value: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(value.timestamp_micros()).expect("valid test timestamp")
}

#[tokio::test]
async fn retry_limits_default_and_updates_reach_the_runtime_snapshot() {
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("retry_after_limit").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let initial = repository.load_runtime_settings().await.unwrap().values;
    assert_eq!(initial.max_same_account_retries, 3);
    assert_eq!(initial.max_retry_after_seconds, 240);
    assert_eq!(
        initial.overload_wait_action,
        OverloadWaitAction::SwitchAccount
    );
    assert_eq!(initial.overload_retry_delays_seconds, [30, 60, 120]);
    for (limit, retries, action, delays) in [
        (60, 0, OverloadWaitAction::SwitchAccount, vec![]),
        (0, 31, OverloadWaitAction::ReturnError, vec![231; 40]),
        (
            u32::MAX,
            2,
            OverloadWaitAction::RetrySameAccount,
            vec![0, 121, 121, 2121, u32::MAX],
        ),
    ] {
        let mut update = settings_with_margin(300);
        update.values.max_same_account_retries = retries;
        update.values.max_retry_after_seconds = limit;
        update.values.overload_wait_action = action;
        update.values.overload_retry_delays_seconds = delays.clone();
        repository.update_runtime_settings(update).await.unwrap();
        let saved = repository.load_runtime_settings().await.unwrap().values;
        assert_eq!(saved.max_same_account_retries, retries);
        assert_eq!(saved.max_retry_after_seconds, limit);
        assert_eq!(saved.overload_wait_action, action);
        assert_eq!(saved.overload_retry_delays_seconds, delays);
        let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
            .load_runtime_snapshot()
            .await
            .unwrap();
        let values = serde_json::to_value(snapshot.settings).unwrap();
        assert_eq!(values["max_same_account_retries"], retries);
        assert_eq!(values["max_retry_after_seconds"], limit);
        assert_eq!(values["overload_wait_action"], action.as_str());
        assert_eq!(
            values["overload_retry_delays_seconds"],
            serde_json::json!(delays)
        );
    }
    for invalid in [-1_i64, i64::from(u32::MAX) + 1] {
        assert!(
            sqlx::query("update runtime_settings set overload_retry_delays_seconds = array[$1::bigint] where id = 1")
                .bind(invalid)
                .execute(&database.pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("update runtime_settings set max_retry_after_seconds = $1 where id = 1")
                .bind(invalid)
                .execute(&database.pool)
                .await
                .is_err()
        );
    }
    database.close().await;
}

#[tokio::test]
async fn openai_request_settings_round_trip_into_snapshot() {
    use gateway_core::settings::{OpenAiCorrelationScope, OpenAiRequestCountry};
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("openai_request_settings").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let snapshots = PgRuntimeSnapshotRepository::new(database.pool.clone());
    let initial = snapshots.load_runtime_snapshot().await.unwrap();
    assert_eq!(
        initial
            .settings
            .openai_request_settings()
            .residency
            .as_deref(),
        None
    );
    assert!(
        initial
            .settings
            .openai_request_settings()
            .oauth_guardian_review_model
    );
    assert_eq!(
        initial.settings.openai_request_settings().request_country,
        OpenAiRequestCountry::Default {}
    );

    assert_eq!(
        initial.settings.openai_request_settings().correlation_scope,
        OpenAiCorrelationScope::ClientAccount
    );
    for (enabled, country, correlation_scope) in [
        (
            true,
            OpenAiRequestCountry::Custom {
                country: "CA".into(),
            },
            OpenAiCorrelationScope::ClientKey,
        ),
        (
            true,
            OpenAiRequestCountry::FollowLocation {},
            OpenAiCorrelationScope::ClientAccount,
        ),
        (
            false,
            OpenAiRequestCountry::Passthrough {},
            OpenAiCorrelationScope::ClientKey,
        ),
        (
            false,
            OpenAiRequestCountry::Default {},
            OpenAiCorrelationScope::ClientAccount,
        ),
    ] {
        let mut update = settings_with_margin(600);
        let headers = gateway_core::settings::OpenAiRequestSettings {
            request_country: country.clone(),
            correlation_scope,
            oauth_guardian_review_model: enabled,
            residency: enabled.then(|| "us".to_owned()),
            account_routing_override: enabled.then(|| "us_cr".to_owned()),
        };
        update.values.openai_request_settings = headers.clone();
        repository.update_runtime_settings(update).await.unwrap();
        let saved = repository.load_runtime_settings().await.unwrap();
        assert_eq!(
            saved
                .values
                .openai_request_settings
                .oauth_guardian_review_model,
            enabled
        );
        assert_eq!(
            saved.values.openai_request_settings.request_country,
            country
        );
        assert_eq!(saved.values.openai_request_settings, headers);
        assert_eq!(
            gateway_core::provider_ports::ProviderRuntimePolicyPort::load_openai_request_settings(
                &repository
            )
            .await
            .unwrap(),
            headers
        );
        let snapshot = snapshots.load_runtime_snapshot().await.unwrap();
        assert_eq!(
            snapshot
                .settings
                .openai_request_settings()
                .oauth_guardian_review_model,
            enabled
        );
        assert_eq!(
            snapshot.settings.openai_request_settings().request_country,
            country
        );
        assert_eq!(snapshot.settings.openai_request_settings(), &headers);
        assert_eq!(snapshot.config_revision, saved.config_revision);
    }
    for invalid in [
        serde_json::json!({"mode":"custom","country":"ca"}),
        serde_json::json!({"mode":"custom","country":null}),
        serde_json::json!({"mode":"custom","country":"CA","extra":1}),
        serde_json::json!({"mode":"follow_location","country":"CA"}),
    ] {
        assert!(
            sqlx::query(
                "update runtime_settings set openai_request_settings_json = jsonb_set(openai_request_settings_json, '{requestCountry}', $1) where id = 1"
            )
            .bind(sqlx::types::Json(invalid))
            .execute(&database.pool)
            .await
            .is_err()
        );
    }
    database.close().await;
}

#[tokio::test]
async fn concurrency_queue_settings_round_trip_into_the_runtime_snapshot() {
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("queue_settings").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        (
            before.values.max_concurrent_per_account,
            before.values.max_waiting_per_key,
            before.values.max_waiting_per_account,
            before.values.key_queue_timeout_seconds,
            before.values.account_queue_timeout_seconds,
            before.values.switch_account_on_queue_failure,
            before.values.openai_guardian_reserved_concurrency,
        ),
        (3, 10, 10, 30, 30, false, 5)
    );
    let mut update = settings_with_margin(1234);
    update.values.max_concurrent_per_account = 7;
    update.values.max_rpm_per_account = 29;
    update.values.refresh_concurrency = 12;
    update.values.max_waiting_per_key = 5;
    update.values.max_waiting_per_account = 7;
    update.values.key_queue_timeout_seconds = 12;
    update.values.account_queue_timeout_seconds = 5;
    update.values.switch_account_on_queue_failure = true;
    update.values.openai_guardian_reserved_concurrency = 1;
    repository.update_runtime_settings(update).await.unwrap();
    let settings = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        (
            settings.values.max_concurrent_per_account,
            settings.values.refresh_concurrency,
            settings.values.refresh_margin_seconds,
            settings.values.max_waiting_per_key,
            settings.values.max_waiting_per_account,
            settings.values.key_queue_timeout_seconds,
            settings.values.account_queue_timeout_seconds,
            settings.values.switch_account_on_queue_failure,
            settings.values.openai_guardian_reserved_concurrency,
        ),
        (7, 12, 1234, 5, 7, 12, 5, true, 1)
    );
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let snapshot_values = serde_json::to_value(&snapshot.settings).unwrap();
    assert_eq!(settings.values.max_rpm_per_account, 29);
    assert_eq!(snapshot_values["max_rpm_per_account"], 29);
    assert_eq!(
        (
            snapshot_values["max_concurrent_per_account"]
                .as_u64()
                .unwrap(),
            snapshot_values["max_waiting_per_key"].as_u64().unwrap(),
            snapshot_values["max_waiting_per_account"].as_u64().unwrap(),
            snapshot_values["key_queue_timeout_seconds"]
                .as_u64()
                .unwrap(),
            snapshot_values["switch_account_on_queue_failure"]
                .as_bool()
                .unwrap(),
            snapshot_values["account_queue_timeout_seconds"]
                .as_u64()
                .unwrap(),
            snapshot_values["openai_guardian_reserved_concurrency"]
                .as_u64()
                .unwrap(),
        ),
        (7, 5, 7, 12, true, 5, 1)
    );
    assert!(snapshot.config_revision > before.config_revision);
    database.close().await;
}

#[tokio::test]
async fn request_location_defaults_and_updates_reach_the_runtime_snapshot() {
    use gateway_core::account::RequestLocation;
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("global_request_location").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(before.values.request_location, RequestLocation::default());
    assert!(!before.values.request_location_enabled);
    let mut update = settings_with_margin(3600);
    update.values.request_location = serde_json::from_value(serde_json::json!({"country":"JP", "region":" Tokyo ", "city":" Tokyo ", "timezone":"Asia/Tokyo"})).unwrap();
    update.values.request_location_enabled = true;
    update.values.account_error_protection.threshold = 17;
    update.values.account_error_protection.window_seconds = 900;
    update.values.account_error_protection.duration_seconds = 3_600;
    update.values.account_error_protection.probe_model = Some("gpt-5.5".to_owned());
    let expected = update.values.request_location.clone().normalized().unwrap();
    let mut disabled = update.clone();
    disabled.values.request_location = expected.clone();
    disabled.values.request_location_enabled = false;
    repository.update_runtime_settings(update).await.unwrap();
    let settings = repository.load_runtime_settings().await.unwrap();
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let snapshot_values = serde_json::to_value(&snapshot.settings).unwrap();
    assert_eq!(settings.values.request_location, expected);
    assert_eq!(
        snapshot_values["request_location"],
        serde_json::to_value(&expected).unwrap()
    );
    assert!(settings.values.request_location_enabled);
    assert!(
        snapshot_values["request_location_enabled"]
            .as_bool()
            .unwrap()
    );
    assert!(snapshot.config_revision > before.config_revision);
    repository.update_runtime_settings(disabled).await.unwrap();
    let disabled_settings = repository.load_runtime_settings().await.unwrap();
    assert!(!disabled_settings.values.request_location_enabled);
    assert_eq!(disabled_settings.values.request_location, expected);
    let disabled_snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let disabled_snapshot_values = serde_json::to_value(&disabled_snapshot.settings).unwrap();
    assert!(
        !disabled_snapshot_values["request_location_enabled"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        disabled_snapshot_values["request_location"],
        serde_json::to_value(&expected).unwrap()
    );
    // 位置开关与自动冻结共用设置写入，切换位置不能覆盖冻结参数
    for saved in [&settings, &disabled_settings] {
        assert!(saved.values.account_error_protection.enabled);
        assert_eq!(saved.values.account_error_protection.threshold, 17);
        assert_eq!(saved.values.account_error_protection.window_seconds, 900);
        assert_eq!(
            saved.values.account_error_protection.duration_seconds,
            3_600
        );
        assert!(saved.values.account_error_protection.probe_enabled);
        assert_eq!(
            saved.values.account_error_protection.probe_model.as_deref(),
            Some("gpt-5.5")
        );
    }
    assert!(disabled_snapshot.config_revision > snapshot.config_revision);
    for invalid in [
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!({"country":"US", "region":"Ohio", "city":null, "timezone":"America/New_York"}),
    ] {
        assert!(
            sqlx::query("update runtime_settings set request_location_json = $1 where id = 1")
                .bind(sqlx::types::Json(invalid))
                .execute(&database.pool)
                .await
                .is_err()
        );
    }
    assert_eq!(
        repository
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .request_location,
        expected
    );
    database.close().await;
}

#[tokio::test]
async fn error_protection_defaults_off_and_explicit_opt_in_round_trips() {
    let Some(database) = TestDatabase::create("freeze_opt_in").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    assert!(
        !repository
            .load_runtime_settings()
            .await
            .expect("default settings")
            .values
            .account_error_protection
            .enabled
    );
    repository
        .update_runtime_settings(settings_with_margin(3_600))
        .await
        .expect("explicit opt-in");
    assert!(
        repository
            .load_runtime_settings()
            .await
            .expect("settings")
            .values
            .account_error_protection
            .enabled
    );
    database.close().await;
}

#[tokio::test]
async fn decompression_setting_should_persist_and_reach_snapshot_facts() {
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("decompression_settings").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        before.values.responses_max_decompressed_body_bytes,
        64 * 1024 * 1024
    );
    let mut update = settings_with_margin(3600);
    update.values.responses_max_decompressed_body_bytes = 128 * 1024 * 1024;
    repository.update_runtime_settings(update).await.unwrap();
    let reloaded = PgRuntimeSettingsRepository::new(database.pool.clone())
        .load_runtime_settings()
        .await
        .unwrap();
    assert_eq!(
        reloaded.values.responses_max_decompressed_body_bytes,
        128 * 1024 * 1024
    );
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let snapshot_values = serde_json::to_value(&snapshot.settings).unwrap();
    assert_eq!(
        snapshot_values["responses_max_decompressed_body_bytes"],
        reloaded.values.responses_max_decompressed_body_bytes
    );
    assert!(snapshot.config_revision > before.config_revision);
    for invalid in [0, u64::MAX] {
        let mut update = settings_with_margin(3600);
        update.values.responses_max_decompressed_body_bytes = invalid;
        assert!(repository.update_runtime_settings(update).await.is_err());
        assert_eq!(
            repository
                .load_runtime_settings()
                .await
                .unwrap()
                .config_revision,
            reloaded.config_revision
        );
    }
    database.close().await;
}

#[tokio::test]
async fn request_profiles_initialize_once_and_preserve_omitted_providers() {
    use gateway_core::{
        account::OpaqueProviderData, provider_ports::ProviderRuntimePolicyPort,
        routing::ProviderKind,
    };
    let Some(database) = TestDatabase::create("request_profiles").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let openai = ProviderKind::new("openai").unwrap();
    let xai = ProviderKind::new("xai").unwrap();
    let document = |version: &str| {
        OpaqueProviderData::new(
            serde_json::json!({"clientVersion":version})
                .as_object()
                .unwrap()
                .clone(),
        )
    };
    let profiles = [
        (&openai, document("initial-openai")),
        (&xai, document("initial-xai")),
    ];
    for (provider, initial) in &profiles {
        assert_eq!(
            repository
                .initialize_request_profile(provider, initial.clone())
                .await
                .unwrap(),
            *initial
        );
    }
    let revision = repository
        .load_runtime_settings()
        .await
        .unwrap()
        .config_revision;
    for (provider, initial) in &profiles {
        assert_eq!(
            repository
                .initialize_request_profile(provider, document("ignored"))
                .await
                .unwrap(),
            *initial
        );
    }
    assert_eq!(
        repository
            .load_runtime_settings()
            .await
            .unwrap()
            .config_revision,
        revision
    );

    repository
        .update_runtime_settings(settings_with_margin(3600))
        .await
        .unwrap();
    let settings = repository.load_runtime_settings().await.unwrap();
    for (provider, initial) in profiles {
        assert_eq!(settings.request_profiles.get(provider), Some(&initial));
    }
    let mut update = settings_with_margin(3600);
    update.request_profile_updates = BTreeMap::from([
        (openai.clone(), Some(document("openai"))),
        (xai.clone(), Some(document("xai"))),
    ]);
    repository.update_runtime_settings(update).await.unwrap();
    let mut update = settings_with_margin(3600);
    update
        .request_profile_updates
        .insert(xai.clone(), Some(document("edited")));
    repository.update_runtime_settings(update).await.unwrap();
    let settings = repository.load_runtime_settings().await.unwrap();
    for (provider, version) in [(&openai, "openai"), (&xai, "edited")] {
        assert_eq!(
            settings.request_profiles.get(provider),
            Some(&document(version))
        );
        assert_eq!(
            repository
                .initialize_request_profile(provider, document("default"))
                .await
                .unwrap(),
            document(version)
        );
    }
    database.close().await;
}

#[tokio::test]
async fn request_profile_updates_and_initialization_respect_the_merged_limit() {
    use gateway_core::{
        account::OpaqueProviderData, provider_ports::ProviderRuntimePolicyPort,
        routing::ProviderKind,
    };
    let Some(database) = TestDatabase::create("request_profile_deletion").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let kept = ProviderKind::new("provider.kept").unwrap();
    let removed = ProviderKind::new("provider.removed").unwrap();
    let profile = |marker: &str| {
        OpaqueProviderData::new(
            serde_json::json!({"marker":marker})
                .as_object()
                .unwrap()
                .clone(),
        )
    };
    let oversized = profile(&"x".repeat(64 * 1024));
    assert!(
        repository
            .initialize_request_profile(&kept, oversized.clone())
            .await
            .is_err()
    );
    repository
        .initialize_request_profile(&kept, profile("kept"))
        .await
        .unwrap();
    repository
        .initialize_request_profile(&removed, profile("removed"))
        .await
        .unwrap();

    let mut update = settings_with_margin(3_600);
    for n in 0..255 {
        update.request_profile_updates.insert(
            ProviderKind::new(format!("provider.{n}")).unwrap(),
            Some(profile("new")),
        );
    }
    assert!(
        repository
            .update_runtime_settings(update.clone())
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .load_runtime_settings()
            .await
            .unwrap()
            .request_profiles
            .len(),
        2
    );
    update.request_profile_updates.insert(removed.clone(), None);
    repository.update_runtime_settings(update).await.unwrap();
    assert!(
        repository
            .initialize_request_profile(&removed, profile("overflow"))
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .initialize_request_profile(&kept, oversized)
            .await
            .unwrap(),
        profile("kept"),
    );
    let settings = repository.load_runtime_settings().await.unwrap();
    assert_eq!(settings.request_profiles.len(), 256);

    assert_eq!(
        (
            settings.request_profiles.get(&kept),
            settings.request_profiles.get(&removed),
        ),
        (Some(&profile("kept")), None),
    );
    database.close().await;
}

#[tokio::test]
async fn request_profile_projection_is_revision_consistent_and_includes_key_overrides() {
    use gateway_core::{
        account::OpaqueProviderData,
        provider_ports::{ProviderRuntimePolicyPort, ProviderStoreErrorKind},
        routing::ProviderKind,
    };
    let Some(database) = TestDatabase::create("request_profile_projection").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let provider = ProviderKind::new("xai").unwrap();
    assert!(
        repository
            .load_request_profile(&provider)
            .await
            .unwrap()
            .is_none()
    );
    let document = |marker: &str| {
        OpaqueProviderData::new(
            serde_json::json!({"marker":marker})
                .as_object()
                .unwrap()
                .clone(),
        )
    };
    let mut update = settings_with_margin(3600);
    update
        .request_profile_updates
        .insert(provider.clone(), Some(document("global")));
    repository.update_runtime_settings(update).await.unwrap();
    sqlx::query(
        "insert into client_api_keys (
           id, name, key, enabled, max_concurrency, requests_per_minute,
           provider_request_profiles_json, created_at, updated_at
         ) values ($1, $2, $3, true, 0, 0, $4::jsonb, now(), now())",
    )
    .bind("key_profile_projection")
    .bind("profile projection")
    .bind("synthetic-profile-projection-secret")
    .bind(sqlx::types::Json(serde_json::json!({
        "xai":{"marker":"key"}
    })))
    .execute(&database.pool)
    .await
    .unwrap();
    let revision = repository
        .load_runtime_settings()
        .await
        .unwrap()
        .config_revision;
    let revision = gateway_core::routing::ConfigRevision::new(revision.get()).unwrap();
    let profiles = repository
        .load_request_profile_configurations(revision, &provider)
        .await
        .unwrap();
    assert_eq!(profiles.len(), 2);
    assert!(profiles.contains(&document("global")));
    assert!(profiles.contains(&document("key")));
    assert_eq!(
        repository.load_request_profile(&provider).await.unwrap(),
        Some(document("global"))
    );

    repository
        .update_runtime_settings(settings_with_margin(7200))
        .await
        .unwrap();
    let error = repository
        .load_request_profile_configurations(revision, &provider)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderStoreErrorKind::Conflict);
    database.close().await;
}

#[tokio::test]
async fn task_cursors_isolate_providers_and_tasks_across_restarts_and_settings_updates() {
    use gateway_core::{provider_ports::ProviderRuntimePolicyPort, time::DeploymentTimeZone};
    let provider = gateway_core::routing::ProviderKind::new("openai").unwrap();
    let Some(database) = TestDatabase::create("warmup_cursor").await else {
        return;
    };
    let zone = DeploymentTimeZone::default();
    let slot = zone
        .local(Utc::now())
        .date_naive()
        .and_hms_opt(8, 0, 0)
        .unwrap();
    let first = PgRuntimeSettingsRepository::new(database.pool.clone());
    let second = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = first.load_runtime_settings().await.unwrap();
    let (a, b) = tokio::join!(
        first.claim_task_slot(&provider, "warmup", zone, slot),
        second.claim_task_slot(&provider, "warmup", zone, slot)
    );
    assert_ne!(a.unwrap(), b.unwrap(), "the local minute is claimed once");
    let other = gateway_core::routing::ProviderKind::new("antigravity").unwrap();
    assert!(
        first
            .claim_task_slot(&other, "warmup", zone, slot)
            .await
            .unwrap()
    );
    assert!(
        !second
            .claim_task_slot(&other, "warmup", zone, slot)
            .await
            .unwrap()
    );
    // 另一任务可以领取同一分钟，推进它的游标不阻塞下一轮预热
    assert!(
        second
            .claim_task_slot(&provider, "quota_refresh", zone, slot)
            .await
            .unwrap()
    );
    assert!(
        !first
            .claim_task_slot(&provider, "quota_refresh", zone, slot)
            .await
            .unwrap()
    );
    assert!(
        first
            .claim_task_slot(&provider, "quota_refresh", zone, slot + TimeDelta::days(2))
            .await
            .unwrap()
    );
    let after = first.load_runtime_settings().await.unwrap();
    assert_eq!(after.config_revision, before.config_revision);
    assert_eq!(after.updated_at, before.updated_at);
    let restarted = PgRuntimeSettingsRepository::new(database.pool.clone());
    assert!(
        !restarted
            .claim_task_slot(&provider, "warmup", zone, slot)
            .await
            .unwrap()
    );
    assert!(
        restarted
            .claim_task_slot(&provider, "warmup", zone, slot + TimeDelta::hours(5))
            .await
            .unwrap()
    );
    assert!(
        !restarted
            .claim_task_slot(&provider, "warmup", zone, slot)
            .await
            .unwrap(),
        "another slot cannot erase prior deduplication"
    );
    restarted
        .update_runtime_settings(settings_with_margin(3600))
        .await
        .unwrap();
    assert!(
        !restarted
            .claim_task_slot(&provider, "warmup", zone, slot)
            .await
            .unwrap()
    );
    assert!(
        !restarted
            .claim_task_slot(&provider, "warmup", zone, slot - TimeDelta::hours(1))
            .await
            .unwrap(),
        "clock rollback cannot replay an earlier time slot"
    );
    assert!(
        restarted
            .claim_task_slot(&provider, "warmup", zone, slot + TimeDelta::days(1))
            .await
            .unwrap()
    );
    database.close().await;
}

#[tokio::test]
async fn task_cursor_resolves_dst_and_deduplicates_across_timezones() {
    use gateway_core::{provider_ports::ProviderRuntimePolicyPort, time::DeploymentTimeZone};
    let provider = gateway_core::routing::ProviderKind::new("openai").unwrap();
    let Some(database) = TestDatabase::create("warmup_cursor_dst").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let zone: DeploymentTimeZone = "America/New_York".parse().unwrap();
    let slot = chrono::NaiveDate::from_ymd_opt(2026, 11, 1)
        .unwrap()
        .and_hms_opt(1, 30, 0)
        .unwrap();
    assert!(
        repository
            .claim_task_slot(&provider, "warmup", zone, slot)
            .await
            .unwrap()
    );
    let cursor: DateTime<Utc> = sqlx::query_scalar(
        "select last_slot from provider_task_cursors where provider = 'openai' and task = 'warmup'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(
        cursor,
        "2026-11-01T05:30:00Z".parse::<DateTime<Utc>>().unwrap()
    );
    assert!(
        !repository
            .claim_task_slot(&provider, "warmup", zone, slot)
            .await
            .unwrap()
    );
    // 回拨中的重复本地时刻取较早一次，不能误挡后一分的正常调度
    let next = slot + TimeDelta::minutes(1);
    assert!(
        repository
            .claim_task_slot(&provider, "warmup", zone, next)
            .await
            .unwrap()
    );
    let utc: DeploymentTimeZone = "UTC".parse().unwrap();
    assert!(
        !repository
            .claim_task_slot(
                &provider,
                "warmup",
                utc,
                zone.resolve_local(next).unwrap().naive_utc()
            )
            .await
            .unwrap(),
        "changing the deployment timezone cannot reclaim the same instant"
    );
    let missing = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
        .unwrap()
        .and_hms_opt(2, 30, 0)
        .unwrap();
    assert!(
        repository
            .claim_task_slot(&provider, "warmup", zone, missing)
            .await
            .is_err()
    );
    database.close().await;
}

#[tokio::test]
async fn account_affinity_defaults_and_updates_reach_the_snapshot() {
    use gateway_core::account::AccountAffinity;
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("account_affinity").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(before.values.account_affinity, AccountAffinity::Strict);
    assert!(before.values.migrate_session_on_account_loss);
    assert_eq!(before.values.max_account_rotations, 3);
    assert_eq!(before.values.session_affinity_ttl_hours, 24);
    for (mode, budget, ttl) in [
        (AccountAffinity::Preferred, 3, 24),
        (AccountAffinity::Strict, 31, 168),
        (AccountAffinity::Strict, 0, 720),
    ] {
        let mut update = settings_with_margin(3600);
        update.values.account_affinity = mode;
        let migrate = mode != AccountAffinity::Preferred;
        update.values.migrate_session_on_account_loss = migrate;
        update.values.max_account_rotations = budget;
        update.values.session_affinity_ttl_hours = ttl;
        repository.update_runtime_settings(update).await.unwrap();
        let loaded = repository.load_runtime_settings().await.unwrap();
        assert_eq!(
            (
                loaded.values.account_affinity,
                loaded.values.max_account_rotations
            ),
            (mode, budget)
        );
        let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
            .load_runtime_snapshot()
            .await
            .unwrap();
        let snapshot_values = serde_json::to_value(&snapshot.settings).unwrap();
        assert_eq!(
            (
                serde_json::from_value::<AccountAffinity>(
                    snapshot_values["account_affinity"].clone()
                )
                .unwrap(),
                snapshot_values["max_account_rotations"].as_u64().unwrap()
            ),
            (mode, u64::from(budget))
        );
        assert!(snapshot.config_revision > before.config_revision);
        assert_eq!(loaded.values.session_affinity_ttl_hours, ttl);
        assert_eq!(loaded.values.migrate_session_on_account_loss, migrate);
        assert_eq!(snapshot_values["migrate_session_on_account_loss"], migrate);
        assert_eq!(snapshot_values["session_affinity_ttl_hours"], ttl);
    }
    let mut invalid = settings_with_margin(3600);
    invalid.values.max_account_rotations = 32;
    assert!(repository.update_runtime_settings(invalid).await.is_err());
    for sql in [
        "update runtime_settings set session_affinity_ttl_hours = 0 where id = 1",
        "update runtime_settings set session_affinity_ttl_hours = 721 where id = 1",
        "update runtime_settings set max_account_rotations = 32 where id = 1",
        "update runtime_settings set max_account_rotations = -1 where id = 1",
        "update runtime_settings set account_affinity_json = '{}' where id = 1",
        "update runtime_settings set account_affinity_json = '[]' where id = 1",
        "update runtime_settings set account_affinity_json = '{\"mode\":null}' where id = 1",
        "update runtime_settings set account_affinity_json = '{\"mode\":123}' where id = 1",
    ] {
        assert!(sqlx::query(sql).execute(&database.pool).await.is_err());
    }
    assert_eq!(
        repository
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .max_account_rotations,
        0
    );
    database.close().await;
}

#[tokio::test]
async fn reset_credit_weekly_threshold_defaults_unset_and_round_trips() {
    let Some(database) = TestDatabase::create("reset_weekly_threshold").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let settings = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        settings.values.reset_credit_max_weekly_remaining_percent,
        None
    );
    assert!(!settings.values.reset_credit_on_low_weekly_quota);
    assert!(!settings.values.reset_credit_also_on_expiry);
    for threshold in [Some(70), Some(0), Some(100), None] {
        let mut update = settings_with_margin(600);
        update.values.reset_credit_on_low_weekly_quota = true;
        update.values.reset_credit_also_on_expiry = threshold != Some(0);
        update.values.reset_credit_max_weekly_remaining_percent = threshold;
        repository.update_runtime_settings(update).await.unwrap();
        let values = repository.load_runtime_settings().await.unwrap().values;
        assert!(values.reset_credit_on_low_weekly_quota);
        assert_eq!(values.reset_credit_also_on_expiry, threshold != Some(0));
        assert_eq!(values.reset_credit_max_weekly_remaining_percent, threshold);
    }
    for threshold in [-1, 101] {
        assert!(sqlx::query("update runtime_settings set reset_credit_max_weekly_remaining_percent = $1 where id = 1")
            .bind(threshold).execute(&database.pool).await.is_err());
    }
    database.close().await;
}

#[tokio::test]
async fn protection_revision_tracks_only_policy_changes_and_survives_return_to_previous_rules() {
    let Some(database) = TestDatabase::create("protection_revision").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let initial = repository.load_runtime_settings().await.unwrap();
    assert!(!initial.values.account_error_protection.enabled);
    assert!(initial.values.account_error_protection.rules.is_empty());
    assert_eq!(initial.values.session_error_protection, Default::default());
    let session_revision = || {
        sqlx::query_scalar::<_, i64>(
            "select session_error_protection_revision from runtime_settings where id=1",
        )
        .fetch_one(&database.pool)
    };
    let initial_session = session_revision().await.unwrap();
    let mut a = settings_with_margin(300);
    a.values.session_error_protection.enabled = true;
    a.values.session_error_protection.rules = enabled_protection().rules;
    repository.update_runtime_settings(a.clone()).await.unwrap();
    let active_session = session_revision().await.unwrap();
    assert!(active_session > initial_session);
    let first = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        first.account_error_protection_revision,
        first.config_revision
    );
    let mut unrelated = a.clone();
    unrelated.values.max_concurrent_per_account = 17;
    unrelated.values.session_error_protection.message = "请稍后再试".into();
    repository.update_runtime_settings(unrelated).await.unwrap();
    let same = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        same.account_error_protection_revision,
        first.account_error_protection_revision
    );
    assert!(same.config_revision > first.config_revision);
    assert_eq!(same.values.session_error_protection.message, "请稍后再试");
    assert_eq!(session_revision().await.unwrap(), active_session);
    let mut b = a.clone();
    b.values.account_error_protection.rules[0].conditions[0].values =
        vec![Some("different_code".into())];
    repository.update_runtime_settings(b).await.unwrap();
    repository.update_runtime_settings(a).await.unwrap();
    let final_settings = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        final_settings.values.account_error_protection,
        first.values.account_error_protection
    );
    assert!(
        final_settings.account_error_protection_revision > same.account_error_protection_revision
    );
    assert_eq!(session_revision().await.unwrap(), active_session);
    let mut disable = settings_with_margin(300);
    disable.values.session_error_protection = first.values.session_error_protection;
    disable.values.session_error_protection.enabled = false;
    repository.update_runtime_settings(disable).await.unwrap();
    assert!(session_revision().await.unwrap() > active_session);
    database.close().await;
}

#[tokio::test]
async fn websocket_pool_settings_round_trip_into_runtime_snapshot() {
    use gateway_core::settings::OpenAiWebSocketPoolSettings;
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("websocket_pool").await else {
        return;
    };
    let repository = PgRuntimeSettingsRepository::new(database.pool.clone());
    let before = repository.load_runtime_settings().await.unwrap();
    assert_eq!(
        before.values.openai_websocket_pool,
        OpenAiWebSocketPoolSettings::default()
    );
    let expected = OpenAiWebSocketPoolSettings {
        max_age_ms: 60_000,
        max_connecting: 3,
        fast_path_budget_ms: 1_500,
        idle_timeout_ms: 1_000,
        stream_idle_timeout_ms: 0,
    };
    let mut update = settings_with_margin(300);
    update.values.openai_websocket_pool = expected;
    repository.update_runtime_settings(update).await.unwrap();
    let after = repository.load_runtime_settings().await.unwrap();
    assert_eq!(after.values.openai_websocket_pool, expected);
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(*snapshot.settings.openai_websocket_pool(), expected);
    assert!(after.config_revision > before.config_revision);
    database.close().await;
}
