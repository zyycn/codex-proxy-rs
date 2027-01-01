//! Provider 账号存储测试入口，以及凭据与额度端口测试

use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    time::{Duration, SystemTime},
};

mod admin_adapter;
mod authorization;
mod core_adapter;
mod deletion;
mod import_tasks;
mod protection_revision;
mod quota;
mod timestamps;
mod usage_projection;

use chrono::{SubsecRound, TimeDelta, Utc};
use gateway_admin::{
    model::{
        MutationActor, MutationContext, PageSize,
        accounts::{
            AccountListQuery, AccountRuntimeSnapshot, AccountSort, AccountSortField, AccountStatus,
            AccountSummary, AccountUsageWindowQuery, BatchUpdateAccounts, DeleteAccounts,
            SortDirection, UpdateAccount,
        },
        observability::TimeRange,
        provider_credentials::{
            AuthorizationCommit, AuthorizationCredentialCommit, AuthorizationMutationTarget,
            AuthorizationOwnerBinding, PendingAuthorizationMutation, PluginAccountListQuery,
            PreparedCredentialCreate, ProviderDocument,
        },
        reset_credit_automation::{
            PlannedResetCredit, ResetCreditAutomation, ResetCreditAutomationState,
        },
    },
    ports::{reset_credit_automation::ResetCreditAutomationStore, store::AccountStore},
};
use gateway_core::account::{
    AccountErrorReason, AccountStateChange, CredentialCasOutcome, CredentialCasUpdate,
    CredentialRevision, CredentialState, OpaqueProviderData, PlaintextCredential,
    ProviderAccountId, ProviderAccountIdentity, ProviderAccountStore, ProviderAccountUpdate,
    ProviderRefreshQuery, QuotaAccessChange, QuotaAccessState, QuotaEvidence, QuotaObservation,
    QuotaObservationTouch, QuotaState, QuotaWriteOutcome,
};
use gateway_core::routing::{AccountGroupId, ProviderKind};
use gateway_store::{
    ConflictKind, JsonObject, Revision, StoreError,
    postgres::{
        AdminAuditActorKind, AdminAuditEvent, BatchUpdateProviderAccountsAdmin,
        DeleteProviderAccounts, ImportProviderAccounts, NewProviderAccount,
        PgProviderAccountRepository, ProviderAccountAdminRepository, ProviderAccountAdminScope,
        ProviderAccountRepository, ProviderCredentialUpdate, RotateProviderAccount,
        UpdateProviderAccount,
    },
};
use serde_json::json;

use super::{TestDatabase, admin_account_store};

#[derive(sqlx::FromRow)]
struct RecoveredAccountRow {
    enabled: bool,
    credential_state: String,
    quota_access_state: String,
    quota_evidence: Option<String>,
    last_error_message: Option<String>,
    provider_quota_json: Option<serde_json::Value>,
    concurrency_limit: Option<i64>,
    weight: i16,
    provider_credentials_json: serde_json::Value,
    credential_revision: i64,
    access_token_expires_at: Option<chrono::DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct CoreRefreshRow {
    name: String,
    email: Option<String>,
    plan_type: Option<String>,
    provider_credentials_json: serde_json::Value,
    credential_revision: i64,
    credential_state: String,
    last_error_reason: Option<String>,
    last_error_message: Option<String>,
    quota_access_state: String,
    quota_evidence: Option<String>,
    quota_access_observed_at: Option<chrono::DateTime<Utc>>,
    quota_reset_at: Option<chrono::DateTime<Utc>>,
}

#[tokio::test]
async fn refresh_candidates_should_filter_order_and_bound_in_one_query() {
    let Some(database) = TestDatabase::create("provider_refresh_candidates").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let now = Utc::now();
    let mut forced = account("acct_refresh_forced", "user-forced");
    forced.has_refresh_token = true;
    forced.access_token_expires_at = Some(now - TimeDelta::hours(3));
    forced.next_refresh_at = Some(now + TimeDelta::hours(1));
    let mut due = account("acct_refresh_due", "user-due");
    due.has_refresh_token = true;
    due.access_token_expires_at = Some(now);
    let mut retry_later = account("acct_refresh_retry_later", "user-retry-later");
    retry_later.has_refresh_token = true;
    retry_later.access_token_expires_at = Some(now);
    retry_later.next_refresh_at = Some(now + TimeDelta::hours(1));
    let mut disabled = account("acct_refresh_disabled", "user-disabled");
    disabled.has_refresh_token = true;
    disabled.access_token_expires_at = Some(now);
    disabled.enabled = false;
    let mut expired = account("acct_refresh_expired", "user-expired");
    expired.enabled = false;
    expired.has_refresh_token = true;
    expired.access_token_expires_at = Some(now - TimeDelta::hours(4));
    expired.credential_state = CredentialState::Expired;
    let mut other_provider = account("acct_refresh_other", "user-other");
    other_provider.provider_kind = "xai".to_owned();
    other_provider.has_refresh_token = true;
    other_provider.access_token_expires_at = Some(now);
    for candidate in [forced, due, retry_later, disabled, expired, other_provider] {
        repository
            .insert_provider_account(candidate)
            .await
            .expect("insert refresh candidate fixture");
    }

    let observed_at = SystemTime::from(now);
    let query = ProviderRefreshQuery::new(
        ProviderKind::new("openai").expect("Provider kind"),
        observed_at
            .checked_add(Duration::from_secs(5 * 60))
            .expect("refresh boundary"),
        observed_at
            .checked_sub(Duration::from_secs(2 * 60 * 60))
            .expect("force boundary"),
        observed_at,
        NonZeroU32::new(2).expect("positive limit"),
    );
    let candidates = repository
        .list_refresh_candidates(query)
        .await
        .expect("load bounded refresh candidates");

    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.account.id().as_str())
            .collect::<Vec<_>>(),
        vec!["acct_refresh_forced", "acct_refresh_disabled"]
    );
    assert!(candidates.iter().all(|candidate| {
        candidate.credential.expose_to_provider()["access_token"] == "initial-secret"
    }));

    database.close().await;
}

#[tokio::test]
async fn provider_account_should_allow_missing_upstream_user_id() {
    let Some(database) = TestDatabase::create("provider_account_missing_upstream_identity").await
    else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut pending = account("acct_pending_identity", "unused");
    pending.upstream_user_id = None;
    pending.email = None;
    pending.authentication_kind = "api_key".to_owned();
    pending.credential_state = CredentialState::Ready;
    repository
        .insert_provider_account(pending)
        .await
        .expect("insert account without upstream identity");

    let stored = repository
        .load_provider_account("acct_pending_identity")
        .await
        .expect("load account")
        .expect("stored account");
    assert_eq!(
        (
            stored.summary.upstream_user_id,
            stored.summary.credential_state,
        ),
        (None, CredentialState::Ready)
    );

    database.close().await;
}

#[tokio::test]
async fn core_quota_batch_reads_only_observed_accounts_in_one_contract_call() {
    let Some(database) = TestDatabase::create("provider_account_quota_batch").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for id in ["acct_quota_a", "acct_quota_b", "acct_quota_empty"] {
        repository
            .insert_provider_account(account(id, &format!("user-{id}")))
            .await
            .expect("insert quota fixture");
    }
    let revision = CredentialRevision::new(1).expect("revision");
    for (id, remaining) in [("acct_quota_a", 20), ("acct_quota_b", 80)] {
        let observed_at = SystemTime::now();
        let outcome = repository
            .compare_and_swap_quota(QuotaObservation {
                merge_base: None,
                quota_pause: None,
                expected_connection: None,
                plan_type: None,
                account_id: ProviderAccountId::new(id).expect("account id"),
                expected_revision: revision,
                quota: OpaqueProviderData::new(
                    json!({"remaining": remaining})
                        .as_object()
                        .expect("quota object")
                        .clone(),
                ),
                observed_at,
                state: QuotaState::allowed(observed_at),
            })
            .await
            .expect("persist quota");
        assert_eq!(outcome, QuotaWriteOutcome::Updated);
    }

    let mut observations = repository
        .get_quotas(&[
            ProviderAccountId::new("acct_quota_b").expect("account id"),
            ProviderAccountId::new("acct_quota_empty").expect("account id"),
            ProviderAccountId::new("acct_quota_a").expect("account id"),
        ])
        .await
        .expect("read quota batch");
    observations.sort_by(|left, right| left.account_id.cmp(&right.account_id));

    assert_eq!(observations.len(), 2);
    assert_eq!(observations[0].account_id.as_str(), "acct_quota_a");
    assert_eq!(observations[0].expected_revision, revision);
    assert_eq!(observations[0].quota.expose_to_provider()["remaining"], 20);
    assert!(
        observations
            .iter()
            .all(|value| value.state.access() == QuotaAccessState::Allowed)
    );
    assert_eq!(
        current_revision(&database.pool).await,
        1,
        "quota observation is runtime state, not a global configuration mutation"
    );

    database.close().await;
}

#[tokio::test]
async fn planned_weekly_reset_reads_future_unconditional_automation_only() {
    let Some(database) = TestDatabase::create("planned_weekly_reset").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let store = admin_account_store(&database.pool);
    let now = Utc::now();
    let expiry = now + TimeDelta::days(2);
    let ids = [
        ("acct_upcoming_card", true, expiry, None),
        ("acct_disabled_card", false, expiry, None),
        ("acct_expired_card", true, now - TimeDelta::minutes(1), None),
        (
            "acct_retry_card",
            true,
            expiry,
            Some(now + TimeDelta::minutes(1)),
        ),
    ];
    for (id, enabled, expires_at, retry_at) in ids {
        repository
            .insert_provider_account(account(id, &format!("user-{id}")))
            .await
            .unwrap();
        store
            .save_reset_credit_automation(
                &ResetCreditAutomation {
                    account_id: id.to_owned(),
                    enabled,
                    revision: 0,
                    next_run_at: now,
                    state: ResetCreditAutomationState {
                        next_discovery_at: now,
                        credits: vec![PlannedResetCredit {
                            id: "credit_test".to_owned(),
                            expires_at,
                        }],
                        next_weekly_check_at: None,
                        awaiting_weekly_recovery_since: None,
                        pending: None,
                        retry_at,
                        failures: 0,
                        last_result: None,
                    },
                },
                None,
            )
            .await
            .unwrap();
    }
    let accounts = ids.map(|(id, _, _, _)| ProviderAccountId::new(id).unwrap());
    let result = repository.planned_weekly_resets(&accounts).await.unwrap();
    assert_eq!(result.len(), 1);
    let deadline = result[&accounts[0]];
    assert!(
        deadline >= SystemTime::from(expiry - TimeDelta::minutes(10)) - Duration::from_micros(1)
    );
    assert!(deadline < SystemTime::from(expiry - TimeDelta::minutes(9)));

    for settings_sql in [
        "update runtime_settings set reset_credit_max_weekly_remaining_percent = 10",
        "update runtime_settings set reset_credit_max_weekly_remaining_percent = null, reset_credit_on_low_weekly_quota = true",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(settings_sql))
            .execute(&database.pool)
            .await
            .unwrap();
        assert!(
            repository
                .planned_weekly_resets(&accounts)
                .await
                .unwrap()
                .is_empty()
        );
    }
    sqlx::query("update runtime_settings set reset_credit_also_on_expiry = true, reset_credit_max_weekly_remaining_percent = 10")
        .execute(&database.pool)
        .await
        .unwrap();
    assert_eq!(
        repository.planned_weekly_resets(&accounts).await.unwrap(),
        result
    );
    database.close().await;
}

#[tokio::test]
async fn quota_observation_touch_preserves_quota_state_and_advances_account_update_time() {
    let Some(database) = TestDatabase::create("provider_account_quota_touch").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let account_id = ProviderAccountId::new("acct_quota_touch").expect("account id");
    repository
        .insert_provider_account(account(account_id.as_str(), "user-quota-touch"))
        .await
        .expect("insert quota fixture");
    let revision = CredentialRevision::new(1).expect("revision");
    let observed_at = SystemTime::now()
        .checked_sub(Duration::from_secs(60))
        .expect("old observation time");
    let touched_at = observed_at
        .checked_add(Duration::from_secs(90))
        .expect("new observation time");
    let reset_at = observed_at
        .checked_add(Duration::from_secs(3_600))
        .expect("quota reset time");
    let quota_json = json!({
        "rate_limit": {
            "allowed": false,
            "limit_reached": true,
            "primary_window": {"used_percent": 100, "reset_at": 1_900_000_000}
        }
    });
    assert_eq!(
        repository
            .compare_and_swap_quota(QuotaObservation {
                merge_base: None,
                quota_pause: None,
                expected_connection: None,
                plan_type: None,
                account_id: account_id.clone(),
                expected_revision: revision,
                quota: OpaqueProviderData::new(
                    quota_json.as_object().expect("quota object").clone(),
                ),
                observed_at,
                state: QuotaState::exhausted(
                    QuotaEvidence::UsageLimitReached,
                    observed_at,
                    Some(reset_at),
                ),
            })
            .await
            .expect("persist exhausted quota"),
        QuotaWriteOutcome::Updated
    );
    let account_updated_at: chrono::DateTime<Utc> = sqlx::query_scalar(
        "select updated_at from provider_accounts where id = 'acct_quota_touch'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load account update time before quota touch");

    assert_eq!(
        repository
            .touch_quota_observation(QuotaObservationTouch {
                account_id,
                expected_revision: revision,
                observed_at: touched_at,
            })
            .await
            .expect("touch quota refresh time"),
        QuotaWriteOutcome::Updated
    );

    let stored = sqlx::query_as::<
        _,
        (
            serde_json::Value,
            chrono::DateTime<Utc>,
            String,
            Option<String>,
            chrono::DateTime<Utc>,
            Option<chrono::DateTime<Utc>>,
            chrono::DateTime<Utc>,
        ),
    >(
        "select provider_quota_json, quota_observed_at, quota_access_state,
                quota_evidence, quota_access_observed_at, quota_reset_at, updated_at
         from provider_accounts where id = 'acct_quota_touch'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load touched quota row");
    assert_eq!(stored.0, quota_json);
    assert_eq!(
        stored.1.timestamp_micros(),
        chrono::DateTime::<Utc>::from(touched_at).timestamp_micros()
    );
    assert_eq!(stored.2, "exhausted");
    assert_eq!(stored.3.as_deref(), Some("usage_limit_reached"));
    assert_eq!(
        stored.4.timestamp_micros(),
        chrono::DateTime::<Utc>::from(observed_at).timestamp_micros()
    );
    assert_eq!(
        stored.5.map(|value| value.timestamp_micros()),
        Some(chrono::DateTime::<Utc>::from(reset_at).timestamp_micros())
    );
    assert_eq!(
        stored.6.timestamp_micros(),
        chrono::DateTime::<Utc>::from(touched_at).timestamp_micros()
    );
    assert!(stored.6 > account_updated_at);

    database.close().await;
}

#[tokio::test]
async fn delayed_provider_observations_cannot_overwrite_newer_state_or_quota() {
    let Some(database) = TestDatabase::create("provider_account_observation_fence").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let account_id = ProviderAccountId::new("acct_observation_fence").expect("account id");
    repository
        .insert_provider_account(account(account_id.as_str(), "user-observation-fence"))
        .await
        .expect("insert observation fence fixture");
    let revision = CredentialRevision::new(1).expect("revision");
    let newer = SystemTime::now()
        .checked_add(Duration::from_secs(60))
        .expect("newer observation time");
    let older = newer
        .checked_sub(Duration::from_secs(30))
        .expect("older observation time");

    let quota = |marker: &str, observed_at| QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: None,
        plan_type: Some(if marker == "newer" { "pro" } else { "plus" }.to_owned()),
        account_id: account_id.clone(),
        expected_revision: revision,
        quota: OpaqueProviderData::new(
            json!({"marker": marker})
                .as_object()
                .expect("quota object")
                .clone(),
        ),
        observed_at,
        state: QuotaState::allowed(observed_at),
    };
    assert_eq!(
        repository
            .compare_and_swap_quota(quota("newer", newer))
            .await
            .expect("persist newer quota"),
        QuotaWriteOutcome::Updated
    );
    assert_eq!(
        repository
            .compare_and_swap_quota(quota("older", older))
            .await
            .expect("reject older quota"),
        QuotaWriteOutcome::Conflict
    );

    repository
        .apply_state_change(AccountStateChange {
            message: None,
            account_id: account_id.clone(),
            expected_revision: revision,
            credential_state: CredentialState::Invalid,
            observed_at: newer,
            error_reason: Some(AccountErrorReason::CredentialInvalid),
        })
        .await
        .expect("persist newer account state");
    assert!(
        repository
            .apply_state_change(AccountStateChange {
                message: None,
                account_id: account_id.clone(),
                expected_revision: revision,
                credential_state: CredentialState::Ready,
                observed_at: older,
                error_reason: None,
            })
            .await
            .is_err(),
        "a delayed state observation must conflict"
    );

    let current = repository
        .get_account(&account_id)
        .await
        .expect("load fenced account")
        .expect("fenced account");
    assert_eq!(current.credential_state(), CredentialState::Invalid);
    assert_eq!(current.plan_type(), Some("pro"));
    let observed = repository
        .get_quotas(std::slice::from_ref(&account_id))
        .await
        .expect("load fenced quota")
        .pop()
        .expect("fenced quota");
    assert_eq!(observed.quota.expose_to_provider()["marker"], "newer");

    database.close().await;
}

#[tokio::test]
async fn profile_changes_survive_inflight_background_and_manual_token_refresh() {
    let Some(database) = TestDatabase::create("quota_plan_refresh").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let id = ProviderAccountId::new("acct_plan_refresh").unwrap();
    let mut seed = account(id.as_str(), "user-plan-refresh");
    seed.provider_kind = "antigravity".into();
    seed.plan_type = Some("plus".to_owned());
    repository.insert_provider_account(seed).await.unwrap();
    let original = repository.get_account(&id).await.unwrap().unwrap();
    admin_account_store(&database.pool)
        .update_account(
            UpdateAccount {
                platform_icon: None,
                account_id: id.to_string(),
                name: Some("renamed team".to_owned()),
                notes: None,
                enabled: true,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                model_access: None,
                group_ids: vec![],
                outbound_proxy: None,
            },
            &MutationContext {
                actor: MutationActor::System,
                request_id: "rename-before-refresh".to_owned(),
            },
        )
        .await
        .unwrap();
    let config_revision = current_revision(&database.pool).await;
    let observed_at = SystemTime::now();
    let observation = QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: None,
        account_id: id.clone(),
        expected_revision: original.revision(),
        plan_type: Some("pro".to_owned()),
        quota: OpaqueProviderData::new(json!({"plan_type": "pro"}).as_object().unwrap().clone()),
        observed_at,
        state: QuotaState::allowed(observed_at),
    };
    assert_eq!(
        repository
            .compare_and_swap_quota(observation.clone())
            .await
            .unwrap(),
        QuotaWriteOutcome::Updated
    );
    let upgraded = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(upgraded.plan_type(), Some("pro"));
    assert_eq!(upgraded.revision(), original.revision());
    assert_eq!(current_revision(&database.pool).await, config_revision);
    let mut saved_quota = repository
        .get_quotas(std::slice::from_ref(&id))
        .await
        .unwrap();

    let catalog = gateway_core::account::AccountCatalogObservation {
        account_id: id.clone(),
        revision: original.revision(),
        plan: Some("pro".into()),
        etag: Some("registration".into()),
        observed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(100),
    };
    // 首次目录写持有账号共享锁，续期不能漏掉等待 CAS 期间刚提交的正文
    let mut publishing = database.pool.begin().await.unwrap();
    let publisher: i32 =
        sqlx::query_scalar("select pg_backend_pid() from provider_accounts where id=$1 for share")
            .bind(id.as_str())
            .fetch_one(&mut *publishing)
            .await
            .unwrap();

    // 刷新已准备好旧资料，CAS 提交仍须保留数据库中的新名称和套餐
    let refresh = CredentialCasUpdate::new(
        id.clone(),
        original.revision(),
        ProviderAccountUpdate {
            account_id: id.clone(),
            name: original.name().to_owned(),
            email: original.email().map(str::to_owned),
            plan_type: Some("plus".to_owned()),
        },
        PlaintextCredential::new(
            json!({"access_token": "background-refreshed"})
                .as_object()
                .unwrap()
                .clone(),
        ),
        false,
        original.access_token_expires_at(),
        None,
    )
    .unwrap()
    .preserving_profile()
    .with_preserved_catalog_etag(Some("registration".into()));
    let pool = database.pool.clone();
    let renewing = tokio::spawn(async move {
        PgProviderAccountRepository::new(pool)
            .compare_and_swap_credential(refresh)
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
                .bind(publisher).fetch_one(&database.admin).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    sqlx::query("insert into provider_account_model_catalogs (account_id, credential_revision, plan_type, etag, observed_at, document)
                 values ($1, $2, $3, $4, $5, $6)")
        .bind(id.as_str()).bind(i64::try_from(catalog.revision.get()).unwrap())
        .bind(&catalog.plan).bind(&catalog.etag).bind(chrono::DateTime::<Utc>::from(catalog.observed_at))
        .bind(b"catalog".as_slice()).execute(&mut *publishing).await.unwrap();
    publishing.commit().await.unwrap();
    assert!(matches!(
        renewing.await.unwrap(),
        CredentialCasOutcome::Updated(_)
    ));
    let current = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(current.plan_type(), Some("pro"));
    assert_eq!(current.name(), "renamed team");
    saved_quota[0].expected_revision = current.revision();
    assert_eq!(
        repository
            .get_quotas(std::slice::from_ref(&id))
            .await
            .unwrap(),
        saved_quota
    );
    let stale = QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: None,
        plan_type: Some("free".to_owned()),
        ..observation
    };
    assert_eq!(
        repository.compare_and_swap_quota(stale).await.unwrap(),
        QuotaWriteOutcome::Conflict
    );

    let mut credential =
        credential_update(id.as_str(), current.revision().get(), "manual-refreshed");
    credential.preserve_profile = true;
    credential.preserve_catalog_etag = catalog.etag.clone();
    repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: ProviderAccountAdminScope {
                provider_kind: "antigravity".to_owned(),
            },
            profile: profile(id.as_str(), "stale profile"),
            replacement_identity: None,
            credential,
            audit: audit("audit_plan_refresh", "refresh", id.as_str()),
        })
        .await
        .unwrap();
    let refreshed = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(refreshed.plan_type(), Some("pro"));
    assert_eq!(refreshed.name(), "renamed team");
    assert_eq!(refreshed.email(), original.email());
    let catalogs = repository
        .load_account_catalogs(original.provider())
        .await
        .unwrap();
    assert_eq!(catalogs.len(), 1);
    assert_eq!(catalogs[0].accounts[0].revision, refreshed.revision());
    assert_eq!(catalogs[0].accounts[0].observed_at, catalog.observed_at);
    assert_eq!(catalogs[0].document.as_ref(), b"catalog");
    assert!(
        !repository
            .save_account_catalog(&catalog, b"late")
            .await
            .unwrap()
    );
    saved_quota[0].expected_revision = refreshed.revision();
    assert_eq!(
        repository
            .get_quotas(std::slice::from_ref(&id))
            .await
            .unwrap(),
        saved_quota
    );
    let observed_at = SystemTime::now();
    repository
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            account_id: id.clone(),
            expected_revision: refreshed.revision(),
            plan_type: None,
            quota: OpaqueProviderData::new(
                json!({"rate_limit": {"allowed": true}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .unwrap();
    assert_eq!(
        repository
            .get_account(&id)
            .await
            .unwrap()
            .unwrap()
            .plan_type(),
        Some("pro")
    );
    database.close().await;
}

#[tokio::test]
async fn reimport_reuses_only_observations_matching_the_verified_catalog() {
    let Some(database) = TestDatabase::create("reimport_catalog").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    let provider = ProviderKind::new("antigravity").unwrap();
    let id = ProviderAccountId::new("acct_import_catalog").unwrap();
    let seed = || {
        let mut row = account(id.as_str(), "verified-subject");
        row.provider_kind = provider.to_string();
        row
    };
    repo.insert_provider_account(seed()).await.unwrap();
    let observed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1234);
    let catalog = gateway_core::account::AccountCatalogObservation {
        account_id: id.clone(),
        revision: CredentialRevision::new(1).unwrap(),
        plan: Some("pro".into()),
        etag: Some("verified-registration".into()),
        observed_at,
    };
    assert!(
        repo.save_account_catalog(&catalog, b"models")
            .await
            .unwrap()
    );
    let quota = QuotaObservation {
        account_id: id.clone(),
        expected_revision: catalog.revision,
        quota: OpaqueProviderData::new(json!({"remaining":0}).as_object().unwrap().clone()),
        observed_at,
        state: QuotaState::allowed(observed_at),
        expected_connection: None,
        merge_base: None,
        quota_pause: None,
        plan_type: None,
    };
    repo.compare_and_swap_quota(quota.clone()).await.unwrap();
    for (etag, expected_revision) in [("verified-registration", 2), ("different-registration", 3)] {
        let mut reimport = seed();
        reimport.id = "acct_import_candidate".into();
        reimport.plan_type = None;
        reimport.preserve_catalog_etag = Some(etag.into());
        let result = repo
            .import_provider_accounts(ImportProviderAccounts {
                settings: None,
                outbound_proxy: None,
                scope: ProviderAccountAdminScope {
                    provider_kind: provider.to_string(),
                },
                accounts: vec![reimport],
                audit: audit(etag, "import", id.as_str()),
            })
            .await
            .unwrap();
        assert!(result.created_ids.is_empty());
        let current = repo.get_account(&id).await.unwrap().unwrap();
        assert_eq!(current.revision().get(), expected_revision);
        let catalogs = repo.load_account_catalogs(&provider).await.unwrap();
        let snapshots = repo.get_quotas(std::slice::from_ref(&id)).await.unwrap();
        if etag == "verified-registration" {
            assert_eq!(current.plan_type(), Some("pro"));
            assert_eq!(catalogs[0].document.as_ref(), b"models");
            assert_eq!(catalogs[0].accounts[0].revision, current.revision());
            assert_eq!(catalogs[0].accounts[0].observed_at, observed_at);
            assert_eq!(snapshots[0].quota, quota.quota);
            assert_eq!(snapshots[0].expected_revision, current.revision());
        } else {
            assert!(catalogs.is_empty() && snapshots.is_empty());
            assert_eq!(current.plan_type(), None);
        }
    }
    database.close().await;
}

#[tokio::test]
async fn catalog_carry_rejects_a_different_revision_plan_registration_or_identity() {
    let Some(database) = TestDatabase::create("catalog_carry_fences").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let provider = ProviderKind::new("antigravity").unwrap();
    for case in ["revision", "plan", "registration", "identity", "explicit"] {
        let id = ProviderAccountId::new(format!("acct_{case}")).unwrap();
        let mut seed = account(id.as_str(), case);
        seed.provider_kind = provider.as_str().into();
        repository.insert_provider_account(seed).await.unwrap();
        let original = repository.get_account(&id).await.unwrap().unwrap();
        let observation = gateway_core::account::AccountCatalogObservation {
            account_id: id.clone(),
            revision: original.revision(),
            plan: original.plan_type().map(str::to_owned),
            etag: Some("registration".into()),
            observed_at: SystemTime::now(),
        };
        assert!(
            repository
                .save_account_catalog(&observation, b"previous")
                .await
                .unwrap()
        );
        if case == "revision" {
            sqlx::query("update provider_accounts set credential_revision=credential_revision+1 where id=$1")
                .bind(id.as_str()).execute(&database.pool).await.unwrap();
        }
        let current = repository.get_account(&id).await.unwrap().unwrap();
        let mut credential = credential_update(id.as_str(), current.revision().get(), "renewed");
        credential.preserve_profile = case != "plan";
        credential.preserve_catalog_etag = match case {
            "registration" => Some("new-registration".into()),
            "explicit" => None,
            _ => observation.etag,
        };
        repository
            .rotate_provider_account(RotateProviderAccount {
                settings: None,
                scope: ProviderAccountAdminScope {
                    provider_kind: provider.as_str().into(),
                },
                profile: profile(id.as_str(), "updated"),
                replacement_identity: (case == "identity")
                    .then(|| ProviderAccountIdentity::new("replacement".into(), None)),
                credential,
                audit: audit(&format!("audit_{case}"), "refresh", id.as_str()),
            })
            .await
            .unwrap();
        assert!(
            repository
                .load_account_catalogs(&provider)
                .await
                .unwrap()
                .is_empty(),
            "{case}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn credential_error_message_is_persisted_and_cleared_on_recovery() {
    let Some(database) = TestDatabase::create("provider_account_state_message").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let account_id = ProviderAccountId::new("acct_state_message").expect("account ID");
    repository
        .insert_provider_account(account(account_id.as_str(), "user-state-message"))
        .await
        .expect("insert state message fixture");
    let revision = CredentialRevision::new(1).expect("revision");

    repository
        .apply_state_change(AccountStateChange {
            message: Some("upstream returned 402 payment required".to_owned()),
            account_id: account_id.clone(),
            expected_revision: revision,
            credential_state: CredentialState::Invalid,
            observed_at: SystemTime::now(),
            error_reason: Some(AccountErrorReason::CredentialInvalid),
        })
        .await
        .expect("persist error message");
    let stored: Option<String> =
        sqlx::query_scalar("select last_error_message from provider_accounts where id = $1")
            .bind(account_id.as_str())
            .fetch_one(&database.pool)
            .await
            .expect("read error message");
    assert_eq!(
        stored.as_deref(),
        Some("upstream returned 402 payment required")
    );

    repository
        .apply_state_change(AccountStateChange {
            message: Some("Invalid refresh token.".to_owned()),
            account_id: account_id.clone(),
            expected_revision: revision,
            credential_state: CredentialState::Ready,
            observed_at: SystemTime::now(),
            error_reason: Some(AccountErrorReason::AccessTokenExpired),
        })
        .await
        .expect("persist recoverable refresh failure");
    let recoverable: (Option<String>, Option<String>) = sqlx::query_as(
        "select last_error_reason, last_error_message from provider_accounts where id = $1",
    )
    .bind(account_id.as_str())
    .fetch_one(&database.pool)
    .await
    .expect("read recoverable refresh failure");
    assert_eq!(recoverable.0.as_deref(), Some("access_token_expired"));
    assert_eq!(recoverable.1.as_deref(), Some("Invalid refresh token."));

    repository
        .apply_state_change(AccountStateChange {
            message: None,
            account_id: account_id.clone(),
            expected_revision: revision,
            credential_state: CredentialState::Ready,
            observed_at: SystemTime::now(),
            error_reason: None,
        })
        .await
        .expect("recover account");
    let cleared: Option<String> =
        sqlx::query_scalar("select last_error_message from provider_accounts where id = $1")
            .bind(account_id.as_str())
            .fetch_one(&database.pool)
            .await
            .expect("read cleared error message");
    assert_eq!(cleared, None);

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_list_filters_and_sorts_before_pagination_with_retained_usage() {
    let Some(database) = TestDatabase::create("provider_account_terminal_list").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let now = Utc::now();

    let mut alpha = account("acct_alpha", "user-alpha");
    alpha.name = "Zulu".to_owned();
    alpha.email = Some("alpha@example.invalid".to_owned());
    let mut beta = account("acct_beta", "user-beta");
    beta.provider_kind = "xai".to_owned();
    beta.name = "Team".to_owned();
    beta.email = Some("beta@example.invalid".to_owned());
    beta.credential_state = CredentialState::Banned;
    let mut charlie = account("acct_charlie", "user-charlie");
    charlie.name = "Team".to_owned();
    charlie.email = Some("charlie@example.invalid".to_owned());
    let mut invalid = account("acct_invalid", "user-invalid");
    invalid.name = " ".to_owned();
    invalid.email = Some("invalid@example.invalid".to_owned());
    invalid.credential_state = CredentialState::Invalid;
    let mut disabled = account("acct_disabled", "user-disabled");
    disabled.email = Some("disabled@example.invalid".to_owned());
    disabled.enabled = false;
    let mut quota_exhausted = account("acct_quota_exhausted", "user-quota-exhausted");
    quota_exhausted.email = Some("quota-exhausted@example.invalid".to_owned());
    for account in [alpha, beta, charlie, invalid, disabled, quota_exhausted] {
        repository
            .insert_provider_account(account)
            .await
            .expect("insert account list fixture");
    }
    for account_id in ["acct_charlie", "acct_quota_exhausted"] {
        let observed_at = SystemTime::now();
        repository
            .apply_quota_access(QuotaAccessChange {
                account_id: ProviderAccountId::new(account_id).expect("account id"),
                expected_revision: CredentialRevision::new(1).expect("credential revision"),
                state: QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None),
            })
            .await
            .expect("seed exhausted account");
    }

    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_alpha_recent",
            account_id: "acct_alpha",
            provider_kind: "openai",
            model: "gpt-list",
            total_tokens: 10,
            cost_amount: "0.10",
            started_at: now - TimeDelta::minutes(20),
        },
    )
    .await
    .expect("seed alpha usage");
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_beta_recent",
            account_id: "acct_beta",
            provider_kind: "xai",
            model: "grok-list",
            total_tokens: 50,
            cost_amount: "0.50",
            started_at: now - TimeDelta::minutes(5),
        },
    )
    .await
    .expect("seed beta usage");
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_beta_expired_retention",
            account_id: "acct_beta",
            provider_kind: "xai",
            model: "grok-list",
            total_tokens: 500,
            cost_amount: "5.00",
            started_at: now - TimeDelta::days(40),
        },
    )
    .await
    .expect("seed expired beta usage");
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_charlie_recent",
            account_id: "acct_charlie",
            provider_kind: "openai",
            model: "gpt-list",
            total_tokens: 60,
            cost_amount: "0.60",
            started_at: now - TimeDelta::minutes(10),
        },
    )
    .await
    .expect("seed charlie usage");

    let store = admin_account_store(&database.pool);
    let usage_page = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(2).expect("page size"),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: None,
                sort: vec![AccountSort {
                    field: AccountSortField::Usage,
                    direction: SortDirection::Desc,
                }],
            },
            Default::default(),
        )
        .await
        .expect("sort accounts by retained usage");
    assert_eq!(usage_page.config_revision.get(), 1);
    assert_eq!(usage_page.total, 6);
    assert_eq!(
        usage_page.summary,
        AccountSummary {
            total: 6,
            normal: 1,
            quota_paused: 0,
            quota_exhausted: 2,
            rate_limited: 0,
            disabled: 1,
            error: 2,
        }
    );
    assert_eq!(
        usage_page
            .items
            .iter()
            .map(|item| item.account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_charlie", "acct_beta"]
    );

    let name_page = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(4).expect("page size"),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: None,
                sort: vec![AccountSort {
                    field: AccountSortField::Name,
                    direction: SortDirection::Desc,
                }],
            },
            Default::default(),
        )
        .await
        .expect("sort accounts by display name");
    assert_eq!(
        name_page
            .items
            .iter()
            .map(|item| item.account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_alpha", "acct_charlie", "acct_beta", "acct_invalid"]
    );

    let last_used_page = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(2).expect("page size"),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: None,
                sort: vec![AccountSort {
                    field: AccountSortField::LastUsedAt,
                    direction: SortDirection::Desc,
                }],
            },
            Default::default(),
        )
        .await
        .expect("sort accounts by retained last use");
    assert_eq!(
        last_used_page
            .items
            .iter()
            .map(|item| item.account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_beta", "acct_charlie"]
    );

    let filtered = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(10).expect("page size"),
                provider_kind: Some(ProviderKind::new("openai").expect("Provider kind")),
                group_filter: None,
                search: Some("PHA@EXAM".to_owned()),
                status: Some(AccountStatus::Normal),
                sort: Vec::new(),
            },
            Default::default(),
        )
        .await
        .expect("filter account directory");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.summary, usage_page.summary);
    assert_eq!(filtered.items[0].account.id, "acct_alpha");
    assert_eq!(filtered.items[0].account.provider_kind.as_str(), "openai");

    let rate_limited = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(10).expect("page size"),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: Some(AccountStatus::RateLimited),
                sort: Vec::new(),
            },
            gateway_admin::ports::store::AccountListContext {
                runtime: AccountRuntimeSnapshot {
                    model_cooldowns: BTreeMap::new(),
                    protection_rules: std::collections::BTreeMap::new(),
                    cooldown: BTreeMap::from([(
                        "acct_alpha".to_owned(),
                        SystemTime::from(now + TimeDelta::minutes(5)).into(),
                    )]),
                    in_flight: None,
                },
                ..Default::default()
            },
        )
        .await
        .expect("filter active runtime status in PostgreSQL page query");
    assert_eq!(rate_limited.total, 1);
    assert_eq!(rate_limited.items[0].account.id, "acct_alpha");
    assert_eq!(rate_limited.summary.rate_limited, 1);
    assert_eq!(rate_limited.summary.normal, 0);

    let email_domain_page = store
        .list_accounts(
            AccountListQuery {
                page: 2,
                page_size: PageSize::new(2).expect("page size"),
                provider_kind: None,
                group_filter: None,
                search: Some("example.invalid".to_owned()),
                status: None,
                sort: Vec::new(),
            },
            Default::default(),
        )
        .await
        .expect("search accounts by email domain before pagination");
    assert_eq!(email_domain_page.total, 6);
    assert_eq!(email_domain_page.items.len(), 2);
    assert_eq!(email_domain_page.summary, usage_page.summary);

    let error_filter = AccountListQuery {
        page: 1,
        page_size: PageSize::new(10).expect("page size"),
        provider_kind: None,
        group_filter: None,
        search: None,
        status: Some(AccountStatus::Error),
        sort: Vec::new(),
    };
    let error_accounts = store
        .list_accounts(error_filter.clone(), Default::default())
        .await
        .expect("filter error accounts");
    assert_eq!(error_accounts.items.len(), 2);
    assert_eq!(error_accounts.items[0].account.id, "acct_beta");
    assert_eq!(error_accounts.items[1].account.id, "acct_invalid");

    // 候选账号的导入贡献参与排序，筛选范围外的超额负修正不能干扰本页
    sqlx::query(
        "insert into request_analytics_1h
         (bucket_start,collection,dimensions,outcome,schema_version,histogram_version,counts,costs,distributions)
         select date_trunc('hour',$1::timestamptz),'usage_contribution',
                array['openai','',id,'','','','import'],'',0,0,jsonb_build_object('total_tokens',tokens),'{}','{}'
         from (values ('acct_invalid',80),('acct_disabled',-1)) imported(id,tokens)",
    )
    .bind(now - TimeDelta::hours(1))
    .execute(&database.pool)
    .await
    .unwrap();
    let ranked_errors = store
        .list_accounts(
            AccountListQuery {
                page_size: PageSize::new(1).expect("page size"),
                sort: vec![AccountSort {
                    field: AccountSortField::Usage,
                    direction: SortDirection::Desc,
                }],
                ..error_filter
            },
            Default::default(),
        )
        .await
        .expect("rank filtered accounts with aggregate contributions");
    assert_eq!(ranked_errors.total, 2);
    assert_eq!(ranked_errors.summary, usage_page.summary);
    assert_eq!(ranked_errors.items.len(), 1);
    assert_eq!(ranked_errors.items[0].account.id, "acct_invalid");
    // 上游耗尽优先展示，不重复计入本地额度暂停
    sqlx::query("update provider_accounts set quota_paused = true where id in ('acct_alpha', 'acct_charlie')")
        .execute(&database.pool).await.unwrap();
    let paused = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                page_size: PageSize::new(1).unwrap(),
                provider_kind: None,
                group_filter: None,
                search: None,
                status: Some(AccountStatus::QuotaPaused),
                sort: Vec::new(),
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(paused.total, 1);
    assert_eq!(paused.items[0].account.id, "acct_alpha");
    assert_eq!(
        paused.items[0].projection.status,
        AccountStatus::QuotaPaused
    );
    assert_eq!(paused.summary.quota_paused, 1);
    assert_eq!(paused.summary.normal, 0);
    assert_eq!(paused.summary.quota_exhausted, 2);

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_usage_chunks_large_selections_and_preserves_exact_costs() {
    let Some(database) = TestDatabase::create("provider_account_terminal_usage").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_usage_exact", "user-usage-exact"))
        .await
        .expect("insert exact usage account");
    let now = Utc::now();
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_usage_exact",
            account_id: "acct_usage_exact",
            provider_kind: "openai",
            model: "gpt-exact",
            total_tokens: 18,
            cost_amount: "1.2345678901",
            started_at: now - TimeDelta::minutes(1),
        },
    )
    .await
    .expect("seed exact usage request");
    let mut account_ids = vec!["acct_usage_exact".to_owned()];
    account_ids.extend((0..200).map(|index| format!("missing_account_{index}")));

    super::drain_analytics(&database.pool).await;
    let store = admin_account_store(&database.pool);
    let range = TimeRange {
        start: now - TimeDelta::hours(1),
        end: now + TimeDelta::hours(1),
    };
    let mut usage = store
        .load_account_usage(range, &account_ids)
        .await
        .expect("load account usage in bounded chunks");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].account_id, "acct_usage_exact");
    assert_eq!(usage[0].request_count, 1);
    assert_eq!(usage[0].success_count, 1);
    assert_eq!(usage[0].total_tokens, Some(18));
    assert_eq!(usage[0].costs[0].currency, "USD");
    assert_eq!(usage[0].costs[0].amount.as_str(), "1.2345678901");
    assert_eq!(usage[0].request_buckets.len(), 24);
    assert_eq!(
        usage[0]
            .request_buckets
            .iter()
            .map(|bucket| bucket.request_count)
            .sum::<u64>(),
        1,
    );
    assert_eq!(usage[0].models.len(), 1);
    assert_eq!(usage[0].models[0].model, "gpt-exact");
    assert_eq!(usage[0].models[0].costs[0].amount.as_str(), "1.2345678901");
    let summary = store
        .load_account_usage_summary(range, &account_ids)
        .await
        .expect("load directory usage without the hourly timeline");
    usage[0].request_buckets.clear();
    assert_eq!(summary, usage);

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_quota_window_usage_prefers_provider_total_and_falls_back_to_components() {
    let Some(database) = TestDatabase::create("provider_account_quota_window_usage").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_quota_window", "user-quota-window"))
        .await
        .expect("insert quota window account");
    let now = Utc::now();
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_quota_window_recent",
            account_id: "acct_quota_window",
            provider_kind: "openai",
            model: "gpt-window-recent",
            total_tokens: 10,
            cost_amount: "1.25",
            started_at: now - TimeDelta::minutes(30),
        },
    )
    .await
    .expect("seed recent quota window request");
    seed_model_request(
        &database.pool,
        ModelRequestSeed {
            request_id: "req_quota_window_older",
            account_id: "acct_quota_window",
            provider_kind: "openai",
            model: "gpt-window-older",
            total_tokens: 20,
            cost_amount: "2.50",
            started_at: now - TimeDelta::hours(6),
        },
    )
    .await
    .expect("seed older quota window request");
    sqlx::query(
        "update model_requests
         set input_tokens = case id
             when 'req_quota_window_recent' then 7
             when 'req_quota_window_older' then 11
           end,
             output_tokens = case id
             when 'req_quota_window_recent' then 3
             when 'req_quota_window_older' then 9
           end,
             total_tokens = case id
             when 'req_quota_window_recent' then 700
             when 'req_quota_window_older' then null
           end
         where id in ('req_quota_window_recent', 'req_quota_window_older')",
    )
    .execute(&database.pool)
    .await
    .expect("separate provider total from fallback components");

    let short = TimeRange {
        start: now - TimeDelta::hours(5),
        end: now + TimeDelta::minutes(1),
    };
    let week = TimeRange {
        start: now - TimeDelta::weeks(1),
        end: short.end,
    };
    let query = |key: &str, range: TimeRange, models| AccountUsageWindowQuery {
        account_id: "acct_quota_window".to_owned(),
        key: key.to_owned(),
        range,
        models,
    };
    let older = Some(["gpt-window-older".to_owned()].into());
    let windows = [
        query("short", short, None),
        query("long", week, None),
        query("model-short", short, older.clone()),
        query("model-week", week, older),
    ];
    let store = admin_account_store(&database.pool);
    let usage = store.load_account_usage_by_windows(&windows).await.unwrap();
    for (key, requests, tokens) in [("model-short", 0, 0), ("model-week", 1, 20)] {
        let result = usage.iter().find(|result| result.key == key).unwrap();
        assert_eq!(
            (result.usage.request_count, result.usage.total_tokens),
            (requests, Some(tokens))
        );
    }
    let error = store
        .load_quota_forecast_history(&windows[3])
        .await
        .unwrap_err();
    assert_eq!(
        error.kind(),
        gateway_admin::ports::store::AdminStoreErrorKind::Invalid
    );
    super::drain_analytics(&database.pool).await;
    assert_eq!(
        store.load_account_usage_by_windows(&windows).await.unwrap(),
        usage
    );
    let account_usage = |key: &str| &usage.iter().find(|result| result.key == key).unwrap().usage;
    let long = account_usage("long");
    let short = account_usage("short");

    assert_eq!(long.total_tokens, Some(720));
    assert_eq!(long.models.len(), 2);
    assert_eq!(
        long.models
            .iter()
            .map(|model| (model.model.as_str(), model.total_tokens))
            .collect::<Vec<_>>(),
        [
            ("gpt-window-older", Some(20)),
            ("gpt-window-recent", Some(700)),
        ],
    );
    assert_eq!(long.costs.len(), 1);
    assert_eq!(long.costs[0].currency, "USD");
    assert_eq!(long.costs[0].amount.as_str(), "3.75");
    assert_eq!(long.models[0].costs[0].amount.as_str(), "2.5");
    assert_eq!(long.models[1].costs[0].amount.as_str(), "1.25");
    assert_eq!(short.total_tokens, Some(700));
    assert_eq!(short.costs.len(), 1);
    assert_eq!(short.costs[0].currency, "USD");
    assert_eq!(short.costs[0].amount.as_str(), "1.25");
    assert_eq!(short.models.len(), 1);
    assert_eq!(short.models[0].model, "gpt-window-recent");
    assert_eq!(short.models[0].total_tokens, Some(700));

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_quota_windows_assign_crossing_requests_by_completion() {
    let Some(database) = TestDatabase::create("quota_completion_boundaries").await else {
        return;
    };
    PgProviderAccountRepository::new(database.pool.clone())
        .insert_provider_account(account("acct_completion", "quota-completion"))
        .await
        .unwrap();
    let start = Utc::now().trunc_subsecs(6) - TimeDelta::hours(3);
    let end = start + TimeDelta::hours(1);
    for (id, model, time, tokens, amount) in [
        ("before", "gemini", start - TimeDelta::seconds(2), 5, "0.05"),
        (
            "first",
            "gemini",
            start - TimeDelta::milliseconds(43),
            171,
            "0.17",
        ),
        (
            "inside",
            "gemini",
            start + TimeDelta::minutes(5),
            10,
            "0.10",
        ),
        ("end", "gemini", end - TimeDelta::seconds(1), 20, "0.20"),
        (
            "next-model",
            "claude",
            end - TimeDelta::milliseconds(43),
            30,
            "0.30",
        ),
        (
            "spanning",
            "gemini",
            start - TimeDelta::minutes(1),
            40,
            "0.40",
        ),
        (
            "failed",
            "gemini",
            start - TimeDelta::milliseconds(43),
            50,
            "0.50",
        ),
    ] {
        seed_model_request(
            &database.pool,
            ModelRequestSeed {
                request_id: id,
                account_id: "acct_completion",
                provider_kind: "antigravity",
                model,
                total_tokens: tokens,
                cost_amount: amount,
                started_at: time,
            },
        )
        .await
        .unwrap();
    }
    sqlx::query("update model_requests set completed_at=$1 where id='spanning'")
        .bind(end + TimeDelta::seconds(1))
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("update model_requests set outcome='failed',client_status_code=500,upstream_status_code=500 where id='failed'")
        .execute(&database.pool).await.unwrap();
    let window = |key: &str, start, end, models| AccountUsageWindowQuery {
        account_id: "acct_completion".into(),
        key: key.into(),
        range: TimeRange { start, end },
        models,
    };
    let windows = [
        window("current", start, end, None),
        window("next", end, end + TimeDelta::hours(1), None),
        window("claude", start, end, Some(["claude".into()].into())),
    ];
    let store = admin_account_store(&database.pool);
    let before = store.load_account_usage_by_windows(&windows).await.unwrap();
    super::drain_analytics(&database.pool).await;
    assert_eq!(
        store.load_account_usage_by_windows(&windows).await.unwrap(),
        before
    );
    let current = &before
        .iter()
        .find(|row| row.key == "current")
        .unwrap()
        .usage;
    assert_eq!(
        (current.request_count, current.total_tokens),
        (2, Some(181))
    );
    assert_eq!(current.costs[0].amount.as_str(), "0.27");
    assert_eq!(current.last_used_at, Some(start + TimeDelta::minutes(5)));
    assert_eq!(
        current
            .models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        ["gemini"]
    );
    let next = &before.iter().find(|row| row.key == "next").unwrap().usage;
    assert_eq!((next.request_count, next.total_tokens), (3, Some(90)));
    assert_eq!(next.costs[0].amount.as_str(), "0.9");
    let claude = &before.iter().find(|row| row.key == "claude").unwrap().usage;
    assert_eq!(
        (
            claude.request_count,
            claude.total_tokens,
            claude.costs.len()
        ),
        (0, Some(0), 0)
    );
    // 投影完成后再补写终态，窗口查询仍须立即使用最新完成时间
    sqlx::query("update model_requests set completed_at=$1 where id='inside'")
        .bind(end)
        .execute(&database.pool)
        .await
        .unwrap();
    let pending = store.load_account_usage_by_windows(&windows).await.unwrap();
    let current = &pending
        .iter()
        .find(|row| row.key == "current")
        .unwrap()
        .usage;
    assert_eq!(
        (current.request_count, current.total_tokens),
        (1, Some(171))
    );
    assert_eq!(
        current.last_used_at,
        Some(start - TimeDelta::milliseconds(43))
    );
    super::drain_analytics(&database.pool).await;
    assert_eq!(
        store.load_account_usage_by_windows(&windows).await.unwrap(),
        pending
    );

    // 跨界计数在已发布的窗口里按原分类撤销，待投影时则按当前分类撤销。
    sqlx::query(
        "update model_requests set operation='count_tokens', cost_source='unavailable',
         cost_currency=null, cost_amount=null, total_tokens=null where id='next-model'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let counting = store.load_account_usage_by_windows(&windows).await.unwrap();
    let next = counting.iter().find(|row| row.key == "next").unwrap();
    assert_eq!(next.usage.cost_coverage.not_billable_count, 1);
    super::drain_analytics(&database.pool).await;
    assert_eq!(
        store.load_account_usage_by_windows(&windows).await.unwrap(),
        counting
    );
    // 还原未单独标记免费计数的已发布事实，用非整桶窗口走边缘明细。
    sqlx::query(
        "update request_analytics_facts set cost_source='unavailable' where id='next-model'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let edge = window("edge", end - TimeDelta::seconds(1), end, None);
    let rows = store.load_account_usage_by_windows(&[edge]).await.unwrap();
    assert_eq!(rows[0].usage.request_count, 0);
    database.close().await;
}

#[tokio::test]
async fn terminal_admin_quota_window_usage_should_include_only_statusless_websocket() {
    let Some(database) = TestDatabase::create("provider_account_quota_window_websocket").await
    else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account(
            "acct_quota_window_websocket",
            "user-quota-window-websocket",
        ))
        .await
        .expect("insert WebSocket quota window account");
    let now = Utc::now();
    for seed in [
        ModelRequestSeed {
            request_id: "req_quota_window_websocket",
            account_id: "acct_quota_window_websocket",
            provider_kind: "openai",
            model: "gpt-window-websocket",
            total_tokens: 13,
            cost_amount: "1.50",
            started_at: now - TimeDelta::minutes(2),
        },
        ModelRequestSeed {
            request_id: "req_quota_window_statusless_http",
            account_id: "acct_quota_window_websocket",
            provider_kind: "openai",
            model: "gpt-window-statusless-http",
            total_tokens: 29,
            cost_amount: "2.50",
            started_at: now - TimeDelta::minutes(1),
        },
    ] {
        seed_model_request(&database.pool, seed)
            .await
            .expect("seed statusless quota window request");
    }
    sqlx::query(
        "update model_requests
         set client_transport = case id
               when 'req_quota_window_websocket' then 'websocket'
               else 'http_sse'
             end,
             client_status_code = null
         where id in ('req_quota_window_websocket', 'req_quota_window_statusless_http')",
    )
    .execute(&database.pool)
    .await
    .expect("make quota window requests statusless");

    let usage = admin_account_store(&database.pool)
        .load_account_usage_by_windows(&[AccountUsageWindowQuery {
            models: None,
            account_id: "acct_quota_window_websocket".to_owned(),
            key: "statusless".to_owned(),
            range: TimeRange {
                start: now - TimeDelta::hours(1),
                end: now + TimeDelta::minutes(1),
            },
        }])
        .await
        .expect("load statusless quota window usage");

    assert_eq!(
        (
            usage[0].usage.request_count,
            usage[0].usage.success_count,
            usage[0].usage.total_tokens,
            usage[0].usage.costs[0].amount.as_str(),
            usage[0].usage.models[0].model.as_str(),
        ),
        (1, 1, Some(13), "1.5", "gpt-window-websocket"),
    );

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_mutations_keep_revision_account_and_audit_atomic() {
    let Some(database) = TestDatabase::create("provider_account_terminal_mutation").await else {
        return;
    };
    PgProviderAccountRepository::new(database.pool.clone())
        .insert_provider_account(account("acct_terminal_mutation", "user-terminal-mutation"))
        .await
        .expect("insert mutation account");
    let store = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "request_terminal_mutation".to_owned(),
    };

    let result = store
        .update_account(
            UpdateAccount {
                platform_icon: None,
                name: None,
                notes: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_id: "acct_terminal_mutation".to_owned(),
                enabled: false,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: Vec::new(),
            },
            &context,
        )
        .await
        .expect("disable account atomically");
    assert_eq!(result.config_revision.get(), 2);
    let enabled: bool = sqlx::query_scalar(
        "select enabled from provider_accounts where id = 'acct_terminal_mutation'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("read disabled state");
    assert!(!enabled);

    let revision = store
        .delete_accounts(
            DeleteAccounts {
                account_ids: vec!["acct_terminal_mutation".to_owned()],
            },
            &context,
        )
        .await
        .expect("delete disabled account atomically");
    assert_eq!(revision.get(), 3);
    assert_eq!(
        account_count(&database.pool, "acct_terminal_mutation").await,
        0
    );
    let audit_rows: Vec<(String, i64, Vec<String>)> = sqlx::query_as(
        "select action, config_revision, changed_fields
         from admin_audit_events order by config_revision",
    )
    .fetch_all(&database.pool)
    .await
    .expect("load terminal account audits");
    assert_eq!(
        audit_rows,
        vec![
            ("update".to_owned(), 2, vec!["enabled".to_owned()],),
            ("delete".to_owned(), 3, Vec::new()),
        ]
    );

    database.close().await;
}

#[tokio::test]
async fn account_proxy_edits_preserve_credentials_and_clear_egress_without_audit_secrets() {
    let Some(database) = TestDatabase::create("account_proxy").await else {
        return;
    };
    sqlx::query(
        "insert into outbound_proxies (id, name, proxy_url) values ('proxy_next', 'Next', $1)",
    )
    .bind("socks5h://next:new-secret@127.0.0.1:1080")
    .execute(&database.pool)
    .await
    .unwrap();
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut seed = account("acct_proxy", "proxy-user");
    seed.outbound_proxy = Some(
        gateway_core::account::OutboundProxy::parse("http://initial:secret@127.0.0.1:18080")
            .unwrap(),
    );
    repository.insert_provider_account(seed).await.unwrap();
    let store = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "proxy-edit".to_owned(),
    };
    let command = UpdateAccount {
        platform_icon: None,
        name: None,
        notes: None,
        model_access: Default::default(),
        account_id: "acct_proxy".to_owned(),
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        group_ids: vec![],
        outbound_proxy: None,
    };
    store
        .update_account(command.clone(), &context)
        .await
        .unwrap();
    let read = || async {
        sqlx::query_as::<_, (Option<String>, i64)>("select outbound_proxy_url, credential_revision from provider_accounts where id = 'acct_proxy'").fetch_one(&database.pool).await.unwrap()
    };
    assert_eq!(
        read().await,
        (Some("http://initial:secret@127.0.0.1:18080/".to_owned()), 1)
    );
    store
        .update_account(
            UpdateAccount {
                outbound_proxy: Some(gateway_admin::model::proxies::AccountProxySelection::Saved(
                    "proxy_next".to_owned(),
                )),
                ..command.clone()
            },
            &context,
        )
        .await
        .unwrap();
    assert_eq!(read().await.1, 1);
    store
        .update_account(
            UpdateAccount {
                outbound_proxy: Some(gateway_admin::model::proxies::AccountProxySelection::Direct),
                ..command
            },
            &context,
        )
        .await
        .unwrap();
    assert_eq!(read().await, (None, 1));
    let audits: Vec<serde_json::Value> =
        sqlx::query_scalar("select to_jsonb(a) from admin_audit_events a")
            .fetch_all(&database.pool)
            .await
            .unwrap();
    assert!(!serde_json::to_string(&audits).unwrap().contains("secret"));
    database.close().await;
}

#[tokio::test]
async fn account_rename_preserves_facts_and_is_searchable() {
    let Some(database) = TestDatabase::create("account_rename").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut seed = account("acct_rename", "rename-user");
    seed.name = "Original team".to_owned();
    seed.outbound_proxy =
        Some(gateway_core::account::OutboundProxy::parse("http://127.0.0.1:18080").unwrap());
    repository.insert_provider_account(seed).await.unwrap();
    let facts_query = "select to_jsonb(a) - 'name' - 'updated_at'
                       from provider_accounts a where id = 'acct_rename'";
    let before: serde_json::Value = sqlx::query_scalar(facts_query)
        .fetch_one(&database.pool)
        .await
        .unwrap();
    let store = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "rename-account".to_owned(),
    };
    let command = UpdateAccount {
        platform_icon: None,
        account_id: "acct_rename".to_owned(),
        name: Some("  研发团队  ".to_owned()),
        notes: None,
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        model_access: None,
        group_ids: vec![],
        outbound_proxy: None,
    };
    let result = store
        .update_account(command.clone(), &context)
        .await
        .unwrap();
    assert_eq!(result.config_revision.get(), 2);
    let after: serde_json::Value = sqlx::query_scalar(facts_query)
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(after, before);
    for (search, total) in [("研发团队", 1), ("Original team", 0), ("acct_rename@", 1)] {
        let page = store
            .list_accounts(
                AccountListQuery {
                    page: 1,
                    page_size: PageSize::new(20).unwrap(),
                    provider_kind: None,
                    group_filter: None,
                    search: Some(search.to_owned()),
                    status: None,
                    sort: Vec::new(),
                },
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(page.total, total, "{search}");
    }
    let fields: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where admin_request_id = 'rename-account'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(fields, ["name"]);
    let unchanged = store
        .update_account(
            UpdateAccount {
                name: None,
                ..command.clone()
            },
            &context,
        )
        .await
        .unwrap();
    let unchanged_fields: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where config_revision = $1",
    )
    .bind(i64::try_from(unchanged.config_revision.get()).unwrap())
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert!(unchanged_fields.is_empty());
    assert_eq!(
        store
            .load_account("acct_rename", Default::default())
            .await
            .unwrap()
            .unwrap()
            .account
            .name,
        "研发团队"
    );
    store
        .update_account(
            UpdateAccount {
                name: Some("  ".to_owned()),
                ..command
            },
            &context,
        )
        .await
        .unwrap();
    let cleared = store
        .load_account("acct_rename", Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.account.name, "");
    assert_eq!(
        sqlx::query_scalar::<_, serde_json::Value>(facts_query)
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        before
    );
    database.close().await;
}

#[tokio::test]
async fn account_notes_round_trip_and_survive_import_and_scheduling_updates() {
    let Some(database) = TestDatabase::create("account_notes").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_notes", "notes-user"))
        .await
        .unwrap();
    let store = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "notes-edit".to_owned(),
    };
    let command = UpdateAccount {
        platform_icon: None,
        name: None,
        account_id: "acct_notes".to_owned(),
        notes: Some("  团队备用\n下月续费  ".to_owned()),
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        group_ids: vec![],
        outbound_proxy: None,
        model_access: None,
    };
    store
        .update_account(command.clone(), &context)
        .await
        .unwrap();
    let record = store
        .load_account("acct_notes", AccountRuntimeSnapshot::default())
        .await
        .unwrap()
        .unwrap()
        .account;
    assert_eq!(record.notes.as_deref(), Some("团队备用\n下月续费"));
    assert_eq!(record.credential_revision.get(), 1);
    let changed_fields: Vec<String> =
        sqlx::query_scalar("select changed_fields from admin_audit_events")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert!(changed_fields.iter().any(|field| field == "notes"));

    store
        .update_account(
            UpdateAccount {
                notes: None,
                ..command.clone()
            },
            &context,
        )
        .await
        .unwrap();
    store
        .batch_update_accounts(
            BatchUpdateAccounts {
                quota_settings: None,
                auto_use_quota_credits: None,
                account_ids: vec!["acct_notes".to_owned()],
                enabled: Some(false),
                concurrency_limit: Some(None),
                rpm_limit: None,
                weight: Some(gateway_core::account::AccountWeight::DEFAULT),
                group_ids: Some(vec![]),
                model_access: None,
                outbound_proxy: None,
            },
            Default::default(),
            &context,
        )
        .await
        .unwrap();
    repository
        .import_provider_accounts(ImportProviderAccounts {
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            accounts: vec![account("acct_notes", "notes-user")],
            settings: None,
            outbound_proxy: None,
            audit: audit("audit_notes_import", "import", "acct_notes"),
        })
        .await
        .unwrap();
    let records = repository.list_provider_accounts(None, true).await.unwrap();
    assert_eq!(records[0].notes.as_deref(), Some("团队备用\n下月续费"));
    let audits: String = sqlx::query_scalar("select json_agg(a)::text from admin_audit_events a")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert!(!audits.contains("团队备用"));
    repository
        .import_provider_accounts(ImportProviderAccounts {
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            accounts: vec![account("acct_notes", "notes-user")],
            settings: Some(gateway_admin::model::accounts::AccountImportSettings {
                platform_icon: None,
                name: None,
                notes: None,
                enabled: true,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: vec![],
                model_access: None,
            }),
            outbound_proxy: None,
            audit: audit("audit_notes_reimport", "import", "acct_notes"),
        })
        .await
        .unwrap();
    assert_eq!(
        repository
            .load_provider_account("acct_notes")
            .await
            .unwrap()
            .unwrap()
            .summary
            .notes
            .as_deref(),
        Some("团队备用\n下月续费")
    );

    store
        .update_account(
            UpdateAccount {
                notes: Some(" \n\t ".to_owned()),
                ..command
            },
            &context,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .load_account("acct_notes", AccountRuntimeSnapshot::default())
            .await
            .unwrap()
            .unwrap()
            .account
            .notes,
        None
    );
    database.close().await;
}

#[tokio::test]
async fn invalid_account_notes_roll_back_scheduling_revision_and_audit() {
    let Some(database) = TestDatabase::create("account_notes_rollback").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_notes", "notes-user"))
        .await
        .unwrap();
    let before = repository
        .load_provider_account("acct_notes")
        .await
        .unwrap()
        .unwrap();
    let revision: i64 =
        sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    let result = admin_account_store(&database.pool)
        .update_account(
            UpdateAccount {
                platform_icon: None,
                name: None,
                account_id: "acct_notes".to_owned(),
                notes: Some("备".repeat(501)),
                enabled: false,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: vec![],
                outbound_proxy: None,
                model_access: None,
            },
            &MutationContext {
                actor: MutationActor::System,
                request_id: "notes-rejected".to_owned(),
            },
        )
        .await;
    assert!(result.is_err());
    assert_eq!(
        repository
            .load_provider_account("acct_notes")
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select config_revision from runtime_settings where id = 1")
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        revision
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from admin_audit_events")
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        0
    );
    database.close().await;
}

#[tokio::test]
async fn account_enable_preserves_facts_and_explicit_recovery_clears_them() {
    const GROUP_ID: &str = "grp_00000000000000000000000000000070";
    let Some(database) = TestDatabase::create("provider_account_recovery").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut seeded = account("acct_recovery", "user-recovery");
    seeded.enabled = false;
    seeded.concurrency_limit = gateway_core::account::AccountConcurrencyLimit::new(7);
    seeded.weight = gateway_core::account::AccountWeight::new(25).expect("weight");
    seeded.credential_state = CredentialState::Invalid;
    repository
        .insert_provider_account(seeded)
        .await
        .expect("insert recoverable account");
    let observed_at = SystemTime::now();
    repository
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: ProviderAccountId::new("acct_recovery").expect("account ID"),
            expected_revision: CredentialRevision::new(1).expect("credential revision"),
            quota: OpaqueProviderData::new(
                json!({
                    "rate_limit": {
                        "allowed": false,
                        "primary_window": {"used_percent": 100, "reset_at": 1_900_000_000}
                    }
                })
                .as_object()
                .expect("quota object")
                .clone(),
            ),
            observed_at,
            state: QuotaState::exhausted(
                QuotaEvidence::UsageLimitReached,
                observed_at,
                Some(observed_at + Duration::from_secs(60)),
            ),
        })
        .await
        .expect("persist exhausted quota");
    sqlx::query(
        "update provider_accounts
         set last_error_reason = 'credential_invalid',
             last_error_message = 'invalid credential',
             access_token_expires_at = now() - interval '1 hour'
         where id = 'acct_recovery'",
    )
    .execute(&database.pool)
    .await
    .expect("seed account error");
    sqlx::query(
        "insert into account_groups (id, name, description, color, enabled, created_at, updated_at)
         values ($1, 'Recovery group', null, '#2563EBFF', true, now(), now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("insert recovery group");
    sqlx::query(
        "insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         values ($1, 'acct_recovery', now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("assign recovery group");
    let before: (serde_json::Value, i64) = sqlx::query_as(
        "select provider_credentials_json, credential_revision
         from provider_accounts where id = 'acct_recovery'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load account before recovery");
    let store = admin_account_store(&database.pool);
    let facts_query = "select to_jsonb(a) - 'enabled' - 'updated_at'
                       from provider_accounts a where id = 'acct_recovery'";
    let before_enable: serde_json::Value = sqlx::query_scalar(facts_query)
        .fetch_one(&database.pool)
        .await
        .expect("load disabled account facts");

    let enabled = store
        .batch_update_accounts(
            BatchUpdateAccounts {
                quota_settings: None,
                auto_use_quota_credits: None,
                account_ids: vec!["acct_recovery".to_owned()],
                enabled: Some(true),
                concurrency_limit: None,
                rpm_limit: None,
                weight: None,
                model_access: None,
                group_ids: None,
                outbound_proxy: None,
            },
            Default::default(),
            &MutationContext {
                actor: MutationActor::System,
                request_id: "request_account_enable".to_owned(),
            },
        )
        .await
        .expect("enable account scheduling");

    assert_eq!(enabled.config_revision.get(), 2);
    assert!(
        repository
            .load_provider_account("acct_recovery")
            .await
            .unwrap()
            .unwrap()
            .summary
            .enabled
    );
    assert_eq!(
        sqlx::query_scalar::<_, serde_json::Value>(facts_query)
            .fetch_one(&database.pool)
            .await
            .expect("load enabled account facts"),
        before_enable
    );
    assert_eq!(
        account_group_ids(&database.pool, "acct_recovery").await,
        [GROUP_ID]
    );
    assert_eq!(
        audit_count(&database.pool, "request_account_enable").await,
        1
    );

    let result = store
        .recover_account(
            &ProviderAccountId::new("acct_recovery").expect("account ID"),
            &MutationContext {
                actor: MutationActor::System,
                request_id: "request_account_recovery".to_owned(),
            },
        )
        .await
        .expect("recover account");

    assert_eq!(result.config_revision.get(), 3);
    let current = sqlx::query_as::<_, RecoveredAccountRow>(
        "select enabled, credential_state, quota_access_state, quota_evidence,
                last_error_message, provider_quota_json, concurrency_limit, weight,
                provider_credentials_json, credential_revision, access_token_expires_at
         from provider_accounts where id = 'acct_recovery'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load recovered account");
    assert!(current.enabled);
    assert_eq!(current.credential_state, "ready");
    assert_eq!(current.quota_access_state, "allowed");
    assert!(current.quota_evidence.is_none());
    assert!(current.last_error_message.is_none());
    assert!(current.provider_quota_json.is_none());
    assert_eq!((current.concurrency_limit, current.weight), (Some(7), 25));
    assert_eq!(
        (
            current.provider_credentials_json,
            current.credential_revision,
        ),
        before
    );
    assert!(current.access_token_expires_at.is_none());
    assert_eq!(
        account_group_ids(&database.pool, "acct_recovery").await,
        [GROUP_ID]
    );
    assert_eq!(
        audit_count(&database.pool, "request_account_recovery").await,
        1
    );

    database.close().await;
}

#[tokio::test]
async fn terminal_batch_update_replaces_state_and_groups_once_or_rolls_back_everything() {
    const GROUP_ID: &str = "grp_00000000000000000000000000000071";
    let Some(database) = TestDatabase::create("provider_account_batch_update").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for (account_id, upstream_user_id) in [
        ("acct_batch_a", "user-batch-a"),
        ("acct_batch_b", "user-batch-b"),
    ] {
        repository
            .insert_provider_account(account(account_id, upstream_user_id))
            .await
            .expect("insert batch account");
    }
    sqlx::query(
        "insert into account_groups (id, name, description, color, enabled, created_at, updated_at)
         values ($1, 'Batch group', null, '#2563EBFF', true, now(), now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("insert batch account group");
    let store = admin_account_store(&database.pool);
    let account_ids = vec!["acct_batch_a".to_owned(), "acct_batch_b".to_owned()];
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "request_batch_update".to_owned(),
    };

    let result = store
        .batch_update_accounts(
            BatchUpdateAccounts {
                quota_settings: None,
                auto_use_quota_credits: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_ids: account_ids.clone(),
                enabled: Some(false),
                concurrency_limit: Some(gateway_core::account::AccountConcurrencyLimit::new(7)),
                rpm_limit: Some(Some(17)),
                weight: Some(gateway_core::account::AccountWeight::new(25).expect("weight")),
                group_ids: Some(vec![AccountGroupId::new(GROUP_ID).expect("group ID")]),
            },
            Default::default(),
            &context,
        )
        .await
        .expect("batch update accounts");

    assert_eq!(result.config_revision.get(), 2);
    assert_eq!(result.account_ids.len(), 2);
    let scheduling: Vec<(bool, Option<i64>, Option<i64>, i16)> = sqlx::query_as(
        "select enabled, concurrency_limit, rpm_limit, weight
         from provider_accounts where id = any($1::text[]) order by id",
    )
    .bind(&account_ids)
    .fetch_all(&database.pool)
    .await
    .expect("load batch account state");
    assert_eq!(
        scheduling,
        [
            (false, Some(7), Some(17), 25),
            (false, Some(7), Some(17), 25)
        ]
    );
    for account_id in &account_ids {
        assert_eq!(
            account_group_ids(&database.pool, account_id).await,
            [GROUP_ID]
        );
    }
    assert_eq!(audit_count(&database.pool, &context.request_id).await, 1);

    let revision_before_failure = current_revision(&database.pool).await;
    let audit_before_failure = audit_count(&database.pool, &context.request_id).await;
    store
        .batch_update_accounts(
            BatchUpdateAccounts {
                quota_settings: None,
                auto_use_quota_credits: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_ids: account_ids.clone(),
                enabled: Some(true),
                concurrency_limit: Some(None),
                rpm_limit: Some(None),
                weight: Some(gateway_core::account::AccountWeight::DEFAULT),
                group_ids: Some(vec![
                    AccountGroupId::new("grp_00000000000000000000000000000072")
                        .expect("missing group ID"),
                ]),
            },
            Default::default(),
            &context,
        )
        .await
        .expect_err("missing group must roll back the batch");

    assert_eq!(
        current_revision(&database.pool).await,
        revision_before_failure
    );
    assert_eq!(
        audit_count(&database.pool, &context.request_id).await,
        audit_before_failure
    );
    let scheduling: Vec<(bool, Option<i64>, Option<i64>, i16)> = sqlx::query_as(
        "select enabled, concurrency_limit, rpm_limit, weight
         from provider_accounts where id = any($1::text[]) order by id",
    )
    .bind(&account_ids)
    .fetch_all(&database.pool)
    .await
    .expect("load rolled back account state");
    assert_eq!(
        scheduling,
        [
            (false, Some(7), Some(17), 25),
            (false, Some(7), Some(17), 25)
        ]
    );
    for account_id in &account_ids {
        assert_eq!(
            account_group_ids(&database.pool, account_id).await,
            [GROUP_ID]
        );
    }

    database.close().await;
}

#[tokio::test]
async fn terminal_admin_delete_removes_enabled_accounts_in_one_transaction() {
    let Some(database) = TestDatabase::create("provider_account_enabled_delete").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for (account_id, upstream_user_id) in [
        ("acct_enabled_delete_a", "user-enabled-delete-a"),
        ("acct_enabled_delete_b", "user-enabled-delete-b"),
    ] {
        repository
            .insert_provider_account(account(account_id, upstream_user_id))
            .await
            .expect("insert enabled account");
    }

    let revision = admin_account_store(&database.pool)
        .delete_accounts(
            DeleteAccounts {
                account_ids: vec![
                    "acct_enabled_delete_a".to_owned(),
                    "acct_enabled_delete_b".to_owned(),
                ],
            },
            &MutationContext {
                actor: MutationActor::System,
                request_id: "request_enabled_delete".to_owned(),
            },
        )
        .await
        .expect("delete enabled account atomically");

    assert_eq!(revision.get(), 2);
    assert_eq!(
        account_count(&database.pool, "acct_enabled_delete_a").await
            + account_count(&database.pool, "acct_enabled_delete_b").await,
        0
    );
    database.close().await;
}

#[tokio::test]
async fn admin_import_updates_the_same_verified_identity_without_rebinding_it() {
    let Some(database) = TestDatabase::create("provider_account_admin_upsert").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };
    let imported = repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![account("acct_admin_upsert", "user-admin-upsert")],
            audit: audit("audit_admin_upsert_create", "import", "acct_admin_upsert"),
        })
        .await
        .expect("create imported account");
    assert_eq!(imported.account_ids, ["acct_admin_upsert"]);
    assert!(imported.created_ids.contains("acct_admin_upsert"));
    sqlx::query(
        "update provider_accounts
         set provider_quota_json = '{}'::jsonb, quota_observed_at = now(),
             updated_at = greatest(updated_at, now())
         where id = 'acct_admin_upsert'",
    )
    .execute(&database.pool)
    .await
    .expect("seed stale quota");

    let mut updated = account("acct_admin_reimport", "user-admin-upsert");
    updated.name = "updated import".to_owned();
    updated.provider_credentials_json = credential_json("updated-import-secret");
    updated.credential_state = CredentialState::Banned;
    let imported = repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![updated],
            audit: audit("audit_admin_upsert_update", "import", "acct_admin_upsert"),
        })
        .await
        .expect("update the same imported identity");
    assert_eq!(imported.account_ids, ["acct_admin_upsert"]);
    assert!(imported.created_ids.is_empty());
    let revision = imported.config_revision;
    assert_eq!(revision.get(), 3);
    let row: (
        String,
        serde_json::Value,
        i64,
        Option<serde_json::Value>,
        String,
    ) = sqlx::query_as(
        "select name, provider_credentials_json, credential_revision, provider_quota_json,
                credential_state
         from provider_accounts where id = 'acct_admin_upsert'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load updated import");
    assert_eq!(row.0, "updated import");
    assert_eq!(row.1["access_token"], "updated-import-secret");
    assert_eq!(row.2, 2);
    assert!(
        row.3.is_none(),
        "credential replacement must clear stale quota"
    );
    assert_eq!(row.4, "banned");

    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope,
            accounts: vec![account("acct_admin_upsert", "another-user")],
            audit: audit("audit_admin_upsert_rebind", "import", "acct_admin_upsert"),
        })
        .await
        .expect_err("an existing account ID must not be rebound");
    assert_eq!(current_revision(&database.pool).await, 3);

    database.close().await;
}

#[tokio::test]
async fn authorization_create_returns_existing_account_id_when_identity_is_upserted() {
    let Some(database) = TestDatabase::create("provider_account_authorization_upsert").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account(
            "acct_authorization_existing",
            "user-authorization-upsert",
        ))
        .await
        .expect("seed existing authorized identity");
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "request_authorization_upsert".to_owned(),
    };
    let provider_kind = ProviderKind::new("openai").expect("OpenAI Provider kind");
    let serde_json::Value::Object(provider_material) =
        json!({ "access_token": "authorized-secret" })
    else {
        unreachable!("credential fixture must be an object");
    };

    let result = admin_account_store(&database.pool)
        .commit_authorization(
            AuthorizationCommit {
                key: gateway_admin::model::provider_credentials::AuthorizationReceiptKey::new(
                    provider_kind.clone(),
                    "authorization-upsert",
                    &context,
                )
                .unwrap(),
                settings: Some(gateway_admin::model::accounts::AccountImportSettings {
                    platform_icon: None,
                    name: None,
                    notes: Some("  OAuth 新建备注  ".to_owned()),
                    model_access: Default::default(),
                    enabled: false,
                    concurrency_limit: None,
                    rpm_limit: None,
                    weight: gateway_core::account::AccountWeight::new(9).expect("weight"),
                    group_ids: Vec::new(),
                }),
                pending: PendingAuthorizationMutation::new(
                    provider_kind.clone(),
                    AuthorizationMutationTarget::Create {
                        name: "authorized account".to_owned(),
                    },
                    AuthorizationOwnerBinding::from_context(&context),
                ),
                credential: AuthorizationCredentialCommit::Create(Box::new(
                    PreparedCredentialCreate {
                        preserve_catalog_etag: None,
                        model_access: Default::default(),
                        outbound_proxy: None,
                        account_id: ProviderAccountId::new("acct_authorization_candidate")
                            .expect("candidate account ID"),
                        provider_kind,
                        name: "authorized account".to_owned(),
                        email: Some("authorized@example.invalid".to_owned()),
                        upstream_user_id: Some("user-authorization-upsert".to_owned()),
                        upstream_account_id: None,
                        plan_type: Some("free".to_owned()),
                        authentication_kind: "oauth".to_owned(),
                        provider_material: ProviderDocument::new(OpaqueProviderData::new(
                            provider_material,
                        )),
                        has_refresh_token: true,
                        access_token_expires_at: Some(Utc::now() + TimeDelta::hours(1)),
                        next_refresh_at: None,
                        enabled: true,
                        credential_state: CredentialState::Ready,
                        credential_observed_at: Utc::now(),
                    },
                )),
            },
            &context,
        )
        .await
        .expect("authorize existing identity");

    let result = result.result;

    assert_eq!(
        (
            result.account_id.as_str(),
            result.credential_revision.map(|revision| revision.get()),
        ),
        ("acct_authorization_existing", Some(2)),
    );
    let settings: (bool, Option<i64>, i16) = sqlx::query_as("select enabled, concurrency_limit, weight from provider_accounts where id = 'acct_authorization_existing'").fetch_one(&database.pool).await.expect("OAuth settings");
    assert_eq!(settings, (false, None, 9));
    assert_eq!(
        repository
            .load_provider_account("acct_authorization_existing")
            .await
            .unwrap()
            .unwrap()
            .summary
            .notes
            .as_deref(),
        Some("OAuth 新建备注")
    );
    database.close().await;
}

#[tokio::test]
async fn authorization_import_rejects_a_saved_proxy_changed_during_oauth() {
    use gateway_admin::{
        model::proxies::{NewProxy, ProxyTestResult, UpdateProxy},
        ports::proxy::ProxyStore,
    };
    let Some(database) = TestDatabase::create("oauth_proxy_guard").await else {
        return;
    };
    let proxies = gateway_store::postgres::PgProxyRepository::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "oauth-proxy".to_owned(),
    };
    let original = gateway_core::account::OutboundProxy::parse("http://127.0.0.1:8080").unwrap();
    let saved = proxies
        .create(
            NewProxy {
                auto_location: false,
                test: None,
                location: None,
                name: "OAuth".to_owned(),
                proxy: original.clone(),
            },
            &context,
        )
        .await
        .unwrap()
        .record;
    let success = ProxyTestResult {
        location: Default::default(),
        success: true,
        latency_ms: 1,
        exit_ip: Some("203.0.113.5".parse().unwrap()),
        exit_ipv4: Some("203.0.113.5".parse().unwrap()),
        exit_ipv6: None,
        message: "Connected".to_owned(),
    };
    proxies
        .record_test(&saved.id, saved.revision, success.clone(), &context)
        .await
        .unwrap();
    let replacement = gateway_core::account::OutboundProxy::parse("http://127.0.0.1:9090").unwrap();
    let edited = proxies
        .update(
            UpdateProxy {
                block_fallback_when_disabled: None,
                max_websocket_connections: None,
                enabled: None,
                auto_location: None,
                test: None,
                location: None,
                id: saved.id.clone(),
                revision: saved.revision,
                name: saved.name,
                proxy: Some(replacement.clone()),
            },
            &context,
        )
        .await
        .unwrap()
        .record;
    proxies
        .record_test(&edited.id, edited.revision, success, &context)
        .await
        .unwrap();
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut candidate = account("acct_oauth_proxy", "oauth-user");
    candidate.outbound_proxy = Some(original);
    let command = |candidate: NewProviderAccount| ImportProviderAccounts {
        settings: None,
        outbound_proxy: Some(gateway_admin::model::proxies::ImportProxyBinding {
            id: saved.id.clone(),
            proxy: candidate.outbound_proxy.clone().unwrap(),
        }),
        scope: ProviderAccountAdminScope {
            provider_kind: "openai".to_owned(),
        },
        accounts: vec![candidate],
        audit: audit("audit_oauth_proxy", "authorize", "acct_oauth_proxy"),
    };
    assert!(
        repository
            .import_provider_accounts(command(candidate.clone()))
            .await
            .is_err()
    );
    assert_eq!(account_count(&database.pool, "acct_oauth_proxy").await, 0);
    candidate.outbound_proxy = Some(replacement);
    repository
        .import_provider_accounts(command(candidate))
        .await
        .unwrap();
    assert_eq!(
        proxies
            .list_accounts(gateway_admin::model::proxies::ProxyAccountListQuery {
                proxy_id: saved.id.clone(),
                page: 1,
                page_size: gateway_admin::model::PageSize::new(20).unwrap(),
                search: String::new(),
            })
            .await
            .unwrap()
            .items[0]
            .id,
        "acct_oauth_proxy"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from outbound_proxies")
            .fetch_one(&database.pool)
            .await
            .unwrap(),
        1
    );
    database.close().await;
}

#[tokio::test]
async fn core_refresh_cas_updates_profile_and_credential_under_one_revision() {
    let Some(database) = TestDatabase::create("provider_account_core_refresh").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(NewProviderAccount {
            preserve_catalog_etag: None,
            model_access: Default::default(),
            outbound_proxy: None,
            id: "acct_core_refresh".to_owned(),
            provider_kind: "xai".to_owned(),
            name: "before refresh".to_owned(),
            email: Some("before@example.invalid".to_owned()),
            upstream_user_id: Some("upstream-core-refresh".to_owned()),
            upstream_account_id: None,
            plan_type: Some("free".to_owned()),
            authentication_kind: "oauth".to_owned(),
            provider_credentials_json: credential_json("before-secret"),
            has_refresh_token: false,
            access_token_expires_at: Some(Utc::now() + TimeDelta::minutes(5)),
            next_refresh_at: None,
            enabled: true,
            concurrency_limit: None,
            rpm_limit: None,
            weight: gateway_core::account::AccountWeight::DEFAULT,
            credential_state: CredentialState::Ready,
            credential_observed_at: Utc::now(),
        })
        .await
        .expect("seed provider account");
    sqlx::query(
        "update provider_accounts
         set last_error_reason = 'access_token_expired',
             last_error_message = 'stale refresh failure'
         where id = 'acct_core_refresh'",
    )
    .execute(&database.pool)
    .await
    .expect("seed refresh failure details");

    let account_id = ProviderAccountId::new("acct_core_refresh").expect("account ID");
    let quota_observed_at = SystemTime::now();
    let quota_reset_at = quota_observed_at
        .checked_add(Duration::from_secs(3_600))
        .expect("quota reset time");
    assert_eq!(
        repository
            .apply_quota_access(QuotaAccessChange {
                account_id: account_id.clone(),
                expected_revision: CredentialRevision::new(1).expect("credential revision"),
                state: QuotaState::exhausted(
                    QuotaEvidence::UsageLimitReached,
                    quota_observed_at,
                    Some(quota_reset_at),
                ),
            })
            .await
            .expect("seed quota exhaustion"),
        QuotaWriteOutcome::Updated
    );
    let state_observed_at = SystemTime::now();
    let refreshed = CredentialCasUpdate::new(
        account_id.clone(),
        CredentialRevision::new(1).expect("credential revision"),
        ProviderAccountUpdate {
            account_id: account_id.clone(),
            name: "after refresh".to_owned(),
            email: Some("after@example.invalid".to_owned()),
            plan_type: Some("premium".to_owned()),
        },
        plaintext_credential("after-secret"),
        true,
        Some(SystemTime::now() + Duration::from_secs(3_600)),
        Some(SystemTime::now() + Duration::from_secs(1_800)),
    )
    .expect("valid refresh update")
    .with_account_state(CredentialState::Ready, state_observed_at, None, None);
    assert_eq!(
        repository
            .compare_and_swap_credential(refreshed)
            .await
            .expect("refresh credential"),
        CredentialCasOutcome::Updated(
            CredentialRevision::new(2).expect("updated credential revision")
        )
    );

    let row = sqlx::query_as::<_, CoreRefreshRow>(
        "select name, email, plan_type, provider_credentials_json, credential_revision,
                credential_state, last_error_reason, last_error_message,
                quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at
         from provider_accounts where id = 'acct_core_refresh'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load refreshed account");
    assert_eq!(row.name, "after refresh");
    assert_eq!(row.email.as_deref(), Some("after@example.invalid"));
    assert_eq!(row.plan_type.as_deref(), Some("premium"));
    assert_eq!(
        row.provider_credentials_json["access_token"],
        "after-secret"
    );
    assert_eq!(row.credential_revision, 2);
    assert_eq!(row.credential_state, "ready");
    assert_eq!(row.last_error_reason, None);
    assert_eq!(row.last_error_message, None);
    assert_eq!(row.quota_access_state, "exhausted");
    assert_eq!(row.quota_evidence.as_deref(), Some("usage_limit_reached"));
    assert_eq!(
        row.quota_access_observed_at
            .map(|value| value.timestamp_micros()),
        Some(chrono::DateTime::<Utc>::from(quota_observed_at).timestamp_micros())
    );
    assert_eq!(
        row.quota_reset_at.map(|value| value.timestamp_micros()),
        Some(chrono::DateTime::<Utc>::from(quota_reset_at).timestamp_micros())
    );

    assert!(
        repository
            .load_credential(
                &account_id,
                CredentialRevision::new(1).expect("stale credential revision"),
            )
            .await
            .is_err()
    );
    let current = repository
        .load_current_credential(&account_id)
        .await
        .expect("load current credential without a caller revision");
    assert_eq!(current.account.revision().get(), 2);
    assert_eq!(
        current.credential.expose_to_provider()["access_token"],
        "after-secret"
    );

    let stale = CredentialCasUpdate::new(
        account_id.clone(),
        CredentialRevision::new(1).expect("stale credential revision"),
        ProviderAccountUpdate {
            account_id,
            name: "must not persist".to_owned(),
            email: None,
            plan_type: None,
        },
        plaintext_credential("must-not-persist"),
        false,
        Some(SystemTime::now() + Duration::from_secs(3_600)),
        None,
    )
    .expect("valid stale update");
    assert_eq!(
        repository
            .compare_and_swap_credential(stale)
            .await
            .expect("stale CAS is an outcome"),
        CredentialCasOutcome::Conflict
    );
    let unchanged: (String, serde_json::Value, i64) = sqlx::query_as(
        "select name, provider_credentials_json, credential_revision
         from provider_accounts where id = 'acct_core_refresh'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load account after stale CAS");
    assert_eq!(unchanged.0, "after refresh");
    assert_eq!(unchanged.1["access_token"], "after-secret");
    assert_eq!(unchanged.2, 2);
    assert_eq!(
        current_revision(&database.pool).await,
        1,
        "credential refresh advances only credential_revision"
    );

    database.close().await;
}

#[tokio::test]
async fn provider_account_admin_mutations_are_scoped_audited_and_atomic() {
    let Some(database) = TestDatabase::create("provider_account_admin").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };

    let imported = repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![
                account("acct_admin_a", "user-admin-a"),
                account("acct_admin_b", "user-admin-b"),
            ],
            audit: audit("audit_account_batch", "import_batch", "provider_accounts"),
        })
        .await
        .expect("import provider accounts");
    assert_eq!(imported.config_revision.get(), 2);
    let ready: (bool, String) =
        sqlx::query_as("select enabled, credential_state from provider_accounts where id = $1")
            .bind("acct_admin_a")
            .fetch_one(&database.pool)
            .await
            .expect("load ready imported account");
    assert_eq!(ready, (true, "ready".to_owned()));
    let second: (bool, String) =
        sqlx::query_as("select enabled, credential_state from provider_accounts where id = $1")
            .bind("acct_admin_b")
            .fetch_one(&database.pool)
            .await
            .expect("load cooldown imported account");
    assert_eq!(second, (true, "ready".to_owned()));

    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![
                account("acct_admin_transient", "user-admin-transient"),
                account("acct_admin_a", "user-admin-duplicate"),
            ],
            audit: audit(
                "audit_account_failed_batch",
                "import_batch",
                "provider_accounts",
            ),
        })
        .await
        .expect_err("duplicate batch row must roll back the entire import");
    assert_eq!(current_revision(&database.pool).await, 2);
    assert_eq!(
        account_count(&database.pool, "acct_admin_transient").await,
        0
    );

    let wrong_scope = ProviderAccountAdminScope {
        provider_kind: "xai".to_owned(),
    };
    let wrong_scope_error = repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: wrong_scope,
            profile: profile("acct_admin_a", "wrong scope"),
            replacement_identity: None,
            credential: credential_update("acct_admin_a", 1, "wrong-scope-secret"),
            audit: audit("audit_wrong_scope", "rotate", "acct_admin_a"),
        })
        .await
        .expect_err("Provider endpoint must not rotate another Provider account");
    assert!(matches!(
        wrong_scope_error,
        StoreError::Conflict {
            kind: ConflictKind::StaleRevision,
            ..
        }
    ));
    assert_eq!(current_revision(&database.pool).await, 2);

    sqlx::query(
        "update provider_accounts
         set credential_state = 'expired'
         where id = $1",
    )
    .bind("acct_admin_a")
    .execute(&database.pool)
    .await
    .expect("seed stale credential state");

    let rotation = repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: scope.clone(),
            profile: profile("acct_admin_a", "rotated account"),
            replacement_identity: Some(ProviderAccountIdentity::new(
                "user-admin-rebound".to_owned(),
                Some("workspace-admin-rebound".to_owned()),
            )),
            credential: credential_update("acct_admin_a", 1, "rotated-secret"),
            audit: audit("audit_account_rotate", "rotate", "acct_admin_a"),
        })
        .await
        .expect("rotate provider account");
    assert_eq!(rotation.config_revision.get(), 3);
    assert_eq!(rotation.credential_revision.get(), 2);
    let restored: (String, String, Option<String>) = sqlx::query_as(
        "select credential_state, upstream_user_id, upstream_account_id
         from provider_accounts where id = $1",
    )
    .bind("acct_admin_a")
    .fetch_one(&database.pool)
    .await
    .expect("load restored account state");
    assert_eq!(
        restored,
        (
            "ready".to_owned(),
            "user-admin-rebound".to_owned(),
            Some("workspace-admin-rebound".to_owned()),
        )
    );

    let identity_conflict = repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: scope.clone(),
            profile: profile("acct_admin_a", "must roll back"),
            replacement_identity: Some(ProviderAccountIdentity::new(
                "user-admin-b".to_owned(),
                None,
            )),
            credential: credential_update("acct_admin_a", 2, "must-not-persist"),
            audit: audit(
                "audit_account_identity_conflict",
                "reauthorize",
                "acct_admin_a",
            ),
        })
        .await
        .expect_err("upstream identity collision must roll back rotation");
    assert!(matches!(
        identity_conflict,
        StoreError::Conflict {
            kind: ConflictKind::InvalidTransition,
            ..
        }
    ));
    assert_eq!(current_revision(&database.pool).await, 3);
    let unchanged: (String, serde_json::Value, i64, String, Option<String>) = sqlx::query_as(
        "select name, provider_credentials_json, credential_revision,
                upstream_user_id, upstream_account_id
         from provider_accounts where id = $1",
    )
    .bind("acct_admin_a")
    .fetch_one(&database.pool)
    .await
    .expect("load account after identity collision");
    assert_eq!(unchanged.0, "rotated account");
    assert_eq!(unchanged.1["access_token"], "rotated-secret");
    assert_eq!(unchanged.2, 2);
    assert_eq!(unchanged.3, "user-admin-rebound");
    assert_eq!(unchanged.4.as_deref(), Some("workspace-admin-rebound"));

    let revision = repository
        .batch_update_provider_accounts_admin(BatchUpdateProviderAccountsAdmin {
            platform_icon: None,
            pauses: Default::default(),
            quota_settings: None,
            auto_use_quota_credits: None,
            name: None,
            notes: None,
            model_access: Default::default(),
            outbound_proxy: None,
            account_ids: vec!["acct_admin_a".to_owned()],
            enabled: Some(false),
            concurrency_limit: Some(None),
            rpm_limit: None,
            weight: Some(gateway_core::account::AccountWeight::DEFAULT),
            group_ids: Some(Vec::new()),
            audit: audit("audit_account_disable", "disable", "acct_admin_a"),
        })
        .await
        .expect("disable provider account");
    assert_eq!(revision.get(), 4);
    let exports = repository
        .export_provider_accounts(
            scope.clone(),
            vec!["acct_admin_b".to_owned(), "acct_admin_a".to_owned()],
        )
        .await
        .expect("export selected provider accounts");
    assert_eq!(exports[0].summary.id, "acct_admin_b");
    assert_eq!(exports[1].summary.id, "acct_admin_a");
    assert!(!format!("{exports:?}").contains("rotated-secret"));

    let revision = repository
        .delete_provider_accounts_admin(DeleteProviderAccounts {
            scope,
            account_ids: vec!["acct_admin_a".to_owned(), "acct_admin_b".to_owned()],
            audit: audit("audit_account_delete", "delete", "provider_accounts"),
        })
        .await
        .expect("delete selected accounts regardless of enabled state");
    assert_eq!(revision.get(), 5);
    assert_eq!(account_count(&database.pool, "acct_admin_a").await, 0);
    assert_eq!(account_count(&database.pool, "acct_admin_b").await, 0);
    let audit_count: i64 = sqlx::query_scalar("select count(*) from admin_audit_events")
        .fetch_one(&database.pool)
        .await
        .expect("count provider account audits");
    assert_eq!(audit_count, 4);

    database.close().await;
}

#[tokio::test]
async fn credential_rotation_and_settings_share_one_transaction() {
    use gateway_admin::model::proxies::AccountProxySelection;
    use gateway_core::account::{AccountConcurrencyLimit, AccountWeight};

    const ACCOUNT_ID: &str = "acct_combined_save";
    const GROUP_ID: &str = "grp_00000000000000000000000000000091";
    let Some(database) = TestDatabase::create("combined_account_save").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account(ACCOUNT_ID, "combined-save-user"))
        .await
        .expect("seed account");
    sqlx::query(
        "insert into account_groups (id, name, color, created_at, updated_at)
         values ($1, 'Combined save', '#2563EBFF', now(), now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("seed group");
    let settings = UpdateAccount {
        platform_icon: None,
        name: Some("  团队新名称  ".to_owned()),
        account_id: ACCOUNT_ID.to_owned(),
        notes: Some("统一保存".to_owned()),
        enabled: false,
        concurrency_limit: Some(AccountConcurrencyLimit::new(3).unwrap()),
        rpm_limit: None,
        weight: AccountWeight::new(7).unwrap(),
        group_ids: vec![AccountGroupId::new(GROUP_ID).unwrap()],
        model_access: None,
        outbound_proxy: Some(AccountProxySelection::Direct),
    };
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };
    let result = repository
        .rotate_provider_account(RotateProviderAccount {
            scope: scope.clone(),
            profile: profile(ACCOUNT_ID, "combined save"),
            replacement_identity: None,
            credential: credential_update(ACCOUNT_ID, 1, "combined-secret"),
            settings: Some(settings.clone()),
            audit: audit("audit_combined_save", "rotate", ACCOUNT_ID),
        })
        .await
        .expect("save credentials and settings");
    assert_eq!(result.config_revision.get(), 2);
    assert_eq!(result.credential_revision.get(), 2);
    let before: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(account) from provider_accounts account where id = $1")
            .bind(ACCOUNT_ID)
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(
        before["provider_credentials_json"]["access_token"],
        "combined-secret"
    );
    assert_eq!(before["enabled"], false);
    assert_eq!(before["concurrency_limit"], 3);
    assert_eq!(before["weight"], 7);
    assert_eq!(before["notes"], "统一保存");
    assert_eq!(before["name"], "团队新名称");
    assert_eq!(
        account_group_ids(&database.pool, ACCOUNT_ID).await,
        [GROUP_ID]
    );

    for (case, expected_revision, invalid_settings) in [
        (
            "missing_group",
            2,
            UpdateAccount {
                name: Some(String::new()),
                enabled: true,
                group_ids: vec![
                    AccountGroupId::new("grp_00000000000000000000000000000092").unwrap(),
                ],
                ..settings.clone()
            },
        ),
        (
            "missing_proxy",
            2,
            UpdateAccount {
                outbound_proxy: Some(AccountProxySelection::Saved("missing_proxy".to_owned())),
                ..settings.clone()
            },
        ),
        (
            "stale_credential",
            1,
            UpdateAccount {
                enabled: true,
                notes: Some("must not persist".to_owned()),
                ..settings.clone()
            },
        ),
    ] {
        repository
            .rotate_provider_account(RotateProviderAccount {
                scope: scope.clone(),
                profile: profile(ACCOUNT_ID, "must not persist"),
                replacement_identity: None,
                credential: credential_update(ACCOUNT_ID, expected_revision, "must-not-persist"),
                settings: Some(invalid_settings),
                audit: audit(&format!("audit_{case}"), "rotate", ACCOUNT_ID),
            })
            .await
            .expect_err("failed combined save must roll back all mutations");
        let after: serde_json::Value = sqlx::query_scalar(
            "select to_jsonb(account) from provider_accounts account where id = $1",
        )
        .bind(ACCOUNT_ID)
        .fetch_one(&database.pool)
        .await
        .unwrap();
        assert_eq!(after, before, "{case}");
        assert_eq!(
            account_group_ids(&database.pool, ACCOUNT_ID).await,
            [GROUP_ID]
        );
        assert_eq!(current_revision(&database.pool).await, 2);
        let audit_count: i64 = sqlx::query_scalar("select count(*) from admin_audit_events")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(audit_count, 1, "{case}");
    }
    for (expected_revision, name) in [(2, Some(String::new())), (3, None)] {
        repository
            .rotate_provider_account(RotateProviderAccount {
                scope: scope.clone(),
                profile: profile(ACCOUNT_ID, ""),
                replacement_identity: None,
                credential: credential_update(ACCOUNT_ID, expected_revision, "cleared-profile"),
                settings: Some(UpdateAccount {
                    name,
                    ..settings.clone()
                }),
                audit: audit(
                    &format!("clear_name_{expected_revision}"),
                    "rotate",
                    ACCOUNT_ID,
                ),
            })
            .await
            .unwrap();
        assert_eq!(
            repository
                .get_account(&ProviderAccountId::new(ACCOUNT_ID).unwrap())
                .await
                .unwrap()
                .unwrap()
                .name(),
            ""
        );
    }
    database.close().await;
}

#[tokio::test]
async fn provider_account_import_and_reauthorization_preserve_existing_memberships() {
    const GROUP_ID: &str = "grp_00000000000000000000000000000091";
    let Some(database) = TestDatabase::create("provider_account_group_assignment").await else {
        return;
    };
    sqlx::query(
        "insert into account_groups
         (id, name, description, color, enabled, created_at, updated_at)
         values ($1, 'Credential group', null, '#2563EBFF', true, now(), now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("seed account group");
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };
    let imported = repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![account("acct_grouped_import", "user-grouped-import")],
            audit: audit("audit_grouped_import", "import", "acct_grouped_import"),
        })
        .await
        .expect("import account without a group");
    assert_eq!(imported.config_revision.get(), 2);
    assert!(
        account_group_ids(&database.pool, "acct_grouped_import")
            .await
            .is_empty()
    );
    assert_eq!(
        audit_count(&database.pool, "request:audit_grouped_import").await,
        1
    );

    sqlx::query(
        "insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         values ($1, $2, now())",
    )
    .bind(GROUP_ID)
    .bind("acct_grouped_import")
    .execute(&database.pool)
    .await
    .expect("assign existing account group");
    sqlx::query("update provider_accounts set concurrency_limit = 9, weight = 40 where id = $1")
        .bind("acct_grouped_import")
        .execute(&database.pool)
        .await
        .expect("set account scheduling before reimport");
    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![account("acct_reimport_candidate", "user-grouped-import")],
            audit: audit("audit_grouped_reimport", "import", "acct_grouped_import"),
        })
        .await
        .expect("reimport existing identity");
    let scheduling: (Option<i64>, i16) =
        sqlx::query_as("select concurrency_limit, weight from provider_accounts where id = $1")
            .bind("acct_grouped_import")
            .fetch_one(&database.pool)
            .await
            .expect("load preserved scheduling");
    assert_eq!(scheduling, (Some(9), 40));
    assert_eq!(
        account_group_ids(&database.pool, "acct_grouped_import").await,
        [GROUP_ID]
    );

    let revision_before_reauthorization = current_revision(&database.pool).await;
    let reauthorized = repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope,
            profile: profile("acct_grouped_import", "reauthorized"),
            replacement_identity: None,
            credential: credential_update("acct_grouped_import", 2, "reauthorized-secret"),
            audit: audit(
                "audit_clear_groups_reauthorize",
                "reauthorize",
                "acct_grouped_import",
            ),
        })
        .await
        .expect("reauthorization preserves groups atomically");
    assert_eq!(
        reauthorized.config_revision.get(),
        u64::try_from(revision_before_reauthorization + 1).expect("revision")
    );
    assert_eq!(
        account_group_ids(&database.pool, "acct_grouped_import").await,
        [GROUP_ID]
    );
    assert_eq!(
        audit_count(&database.pool, "request:audit_clear_groups_reauthorize").await,
        1
    );
    let scheduling: (Option<i64>, i16) =
        sqlx::query_as("select concurrency_limit, weight from provider_accounts where id = $1")
            .bind("acct_grouped_import")
            .fetch_one(&database.pool)
            .await
            .expect("load scheduling after reauthorization");
    assert_eq!(scheduling, (Some(9), 40));

    database.close().await;
}

#[tokio::test]
async fn quota_exhaustion_survives_rotation_only_for_the_same_upstream_identity() {
    let Some(database) = TestDatabase::create("provider_account_rotation_quota").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };
    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![account("acct_rotation_quota", "user-rotation-quota")],
            audit: audit(
                "audit_rotation_quota_import",
                "import",
                "acct_rotation_quota",
            ),
        })
        .await
        .expect("import exhausted account");
    // 模拟应用与数据库的微小时钟偏差，轮换不能把更新时间倒退到已有额度观测之前
    let observed_at = SystemTime::now() + Duration::from_secs(3);
    repository
        .apply_quota_access(QuotaAccessChange {
            account_id: ProviderAccountId::new("acct_rotation_quota").expect("account ID"),
            expected_revision: CredentialRevision::new(1).expect("credential revision"),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, observed_at, None)
                .with_limit_window_minutes(Some(10080)),
        })
        .await
        .expect("persist quota exhaustion");

    repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: scope.clone(),
            profile: profile("acct_rotation_quota", "reauthorized account"),
            replacement_identity: None,
            credential: credential_update("acct_rotation_quota", 1, "reauthorized-secret"),
            audit: audit(
                "audit_rotation_quota_rotate",
                "reauthorize",
                "acct_rotation_quota",
            ),
        })
        .await
        .expect("rotate exhausted account credential");

    let current = repository
        .get_account(&ProviderAccountId::new("acct_rotation_quota").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(current.quota().is_exhausted());
    assert_eq!(current.quota().limit_window_minutes(), Some(10080));

    repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope,
            profile: profile("acct_rotation_quota", "reauthorized account"),
            replacement_identity: Some(ProviderAccountIdentity::new(
                "new-user".into(),
                Some("new-workspace".into()),
            )),
            credential: credential_update("acct_rotation_quota", 2, "new-account-secret"),
            audit: audit("audit_quota_rebind", "reauthorize", "acct_rotation_quota"),
        })
        .await
        .unwrap();
    let account = repository
        .get_account(&ProviderAccountId::new("acct_rotation_quota").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.upstream_account_id(), Some("new-workspace"));
    assert_eq!(account.quota(), QuotaState::unknown());

    database.close().await;
}

#[tokio::test]
async fn xai_quota_exhaustion_preserves_evidence_and_optional_reset_time() {
    let Some(database) = TestDatabase::create("provider_account_xai_quota").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let observed_at = Utc::now().trunc_subsecs(6);
    for (id, evidence, reset_at) in [
        (
            "acct_xai_free_quota",
            QuotaEvidence::AccountLimitReached,
            None,
        ),
        (
            "acct_xai_usage_limit",
            QuotaEvidence::UsageLimitReached,
            Some(observed_at + Duration::from_secs(60)),
        ),
    ] {
        let mut imported = account(id, id);
        imported.provider_kind = "xai".to_owned();
        repository
            .insert_provider_account(imported)
            .await
            .expect("insert xAI account");
        repository
            .apply_quota_access(QuotaAccessChange {
                account_id: ProviderAccountId::new(id).expect("account ID"),
                expected_revision: CredentialRevision::new(1).expect("credential revision"),
                state: QuotaState::exhausted(
                    evidence,
                    observed_at.into(),
                    reset_at.map(Into::into),
                ),
            })
            .await
            .expect("persist xAI quota exhaustion");

        let (provider, state, reason, reset): (
            String,
            String,
            String,
            Option<chrono::DateTime<Utc>>,
        ) = sqlx::query_as(
            "select provider_kind, quota_access_state, quota_evidence, quota_reset_at
             from provider_accounts where id = $1",
        )
        .bind(id)
        .fetch_one(&database.pool)
        .await
        .expect("load persisted xAI quota state");
        assert_eq!(provider, "xai");
        assert_eq!(state, "exhausted");
        assert_eq!(reason, evidence.as_str());
        assert_eq!(reset, reset_at);
    }
    database.close().await;
}

#[tokio::test]
async fn core_refresh_cas_updates_credentials_after_scheduling_is_disabled() {
    let Some(database) = TestDatabase::create("disabled_core_refresh").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let account_id = ProviderAccountId::new("acct_disabled_core_refresh").unwrap();
    repository
        .insert_provider_account(account(account_id.as_str(), "user-disabled-core-refresh"))
        .await
        .unwrap();
    let revision = CredentialRevision::new(1).unwrap();
    repository
        .apply_state_change(AccountStateChange {
            account_id: account_id.clone(),
            expected_revision: revision,
            credential_state: CredentialState::Ready,
            observed_at: SystemTime::now(),
            error_reason: Some(AccountErrorReason::AccessTokenExpired),
            message: Some("previous refresh failure".to_owned()),
        })
        .await
        .unwrap();
    let quota = QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None);
    repository
        .apply_quota_access(QuotaAccessChange {
            account_id: account_id.clone(),
            expected_revision: revision,
            state: quota,
        })
        .await
        .unwrap();
    let refreshed = CredentialCasUpdate::new(
        account_id.clone(),
        revision,
        ProviderAccountUpdate {
            account_id: account_id.clone(),
            name: "unused profile".to_owned(),
            email: None,
            plan_type: None,
        },
        plaintext_credential("refreshed-secret"),
        true,
        Some(SystemTime::now() + Duration::from_secs(3_600)),
        None,
    )
    .unwrap()
    .preserving_profile()
    .with_account_state(CredentialState::Ready, SystemTime::now(), None, None);
    // 模拟刷新在途时停用调度；提交新凭据不能重新启用账号，也不能丢弃刷新结果
    repository.set_enabled(&account_id, false).await.unwrap();
    assert!(matches!(
        repository
            .compare_and_swap_credential(refreshed)
            .await
            .unwrap(),
        CredentialCasOutcome::Updated(_)
    ));
    let current = repository
        .load_current_credential(&account_id)
        .await
        .unwrap();
    assert!(!current.account.enabled());
    assert_eq!(current.account.name(), account_id.as_str());
    assert_eq!(current.account.credential_state(), CredentialState::Ready);
    assert_eq!(current.account.last_error_reason(), None);
    assert_eq!(current.account.last_error_message(), None);
    assert!(current.account.quota().is_exhausted());
    assert_eq!(
        current.credential.expose_to_provider()["access_token"],
        "refreshed-secret"
    );
    assert_eq!(current.account.revision().get(), 2);
    database.close().await;
}

#[tokio::test]
async fn disabled_account_updates_credentials_without_enabling_scheduling() {
    let Some(database) = TestDatabase::create("provider_account_disabled_refresh").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let scope = ProviderAccountAdminScope {
        provider_kind: "openai".to_owned(),
    };
    let account_id = ProviderAccountId::new("acct_disabled_refresh").expect("account ID");
    let mut disabled = account(account_id.as_str(), "user-disabled-refresh");
    disabled.enabled = false;
    disabled.credential_state = CredentialState::Ready;
    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: scope.clone(),
            accounts: vec![disabled],
            audit: audit(
                "audit_disabled_refresh_import",
                "import",
                account_id.as_str(),
            ),
        })
        .await
        .expect("import disabled account");

    repository
        .apply_state_change(AccountStateChange {
            message: Some("refresh token expired".to_owned()),
            account_id: account_id.clone(),
            expected_revision: CredentialRevision::new(1).expect("credential revision"),
            credential_state: CredentialState::Expired,
            observed_at: SystemTime::now(),
            error_reason: Some(AccountErrorReason::CredentialExpired),
        })
        .await
        .expect("record rejected credential while scheduling is disabled");
    let rejected = repository
        .load_current_credential(&account_id)
        .await
        .unwrap();
    assert!(!rejected.account.enabled());
    assert_eq!(
        rejected.account.credential_state(),
        CredentialState::Expired
    );
    assert_eq!(
        rejected.account.last_error_message(),
        Some("refresh token expired")
    );
    repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope,
            profile: profile(account_id.as_str(), "refreshed disabled account"),
            replacement_identity: None,
            credential: credential_update(account_id.as_str(), 1, "disabled-refreshed-secret"),
            audit: audit(
                "audit_disabled_refresh_rotate",
                "refresh",
                account_id.as_str(),
            ),
        })
        .await
        .expect("refresh disabled account credential");

    let current: (bool, String, serde_json::Value, i64) = sqlx::query_as(
        "select enabled, credential_state, provider_credentials_json, credential_revision
         from provider_accounts where id = $1",
    )
    .bind(account_id.as_str())
    .fetch_one(&database.pool)
    .await
    .expect("load disabled account after refresh writes");
    assert!(!current.0);
    assert_eq!(current.1, "ready");
    assert_eq!(current.2["access_token"], "disabled-refreshed-secret");
    assert_eq!(current.3, 2);

    database.close().await;
}

pub(super) fn account(id: &str, upstream_user_id: &str) -> NewProviderAccount {
    NewProviderAccount {
        preserve_catalog_etag: None,
        model_access: Default::default(),
        outbound_proxy: None,
        id: id.to_owned(),
        provider_kind: "openai".to_owned(),
        name: id.to_owned(),
        email: Some(format!("{id}@example.invalid")),
        upstream_user_id: Some(upstream_user_id.to_owned()),
        upstream_account_id: None,
        plan_type: Some("pro".to_owned()),
        authentication_kind: "oauth".to_owned(),
        provider_credentials_json: credential_json("initial-secret"),
        has_refresh_token: false,
        access_token_expires_at: Some(Utc::now() + TimeDelta::hours(1)),
        next_refresh_at: None,
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        credential_state: CredentialState::Ready,
        credential_observed_at: Utc::now(),
    }
}

fn credential_update(account_id: &str, revision: u64, marker: &str) -> ProviderCredentialUpdate {
    ProviderCredentialUpdate {
        preserve_profile: false,
        preserve_catalog_etag: None,
        preserve_credential_state: false,
        preserve_access_token_expiry: false,
        account_id: account_id.to_owned(),
        expected_revision: Revision::new(revision).expect("credential revision"),
        provider_credentials_json: credential_json(marker),
        has_refresh_token: false,
        access_token_expires_at: Some(Utc::now() + TimeDelta::hours(2)),
        next_refresh_at: None,
    }
}

fn profile(account_id: &str, name: &str) -> UpdateProviderAccount {
    UpdateProviderAccount {
        id: account_id.to_owned(),
        name: name.to_owned(),
        email: Some(format!("{account_id}@rotated.example.invalid")),
        plan_type: Some("team".to_owned()),
    }
}

fn credential_json(marker: &str) -> JsonObject {
    JsonObject::try_from_value(
        "provider_credentials_json",
        json!({ "access_token": marker }),
        256 * 1024,
    )
    .expect("credential JSON")
}

fn plaintext_credential(marker: &str) -> PlaintextCredential {
    PlaintextCredential::new(
        [("access_token".to_owned(), json!(marker))]
            .into_iter()
            .collect(),
    )
}

pub(super) fn audit(id: &str, action: &str, entity_ref: &str) -> AdminAuditEvent {
    AdminAuditEvent {
        id: id.to_owned(),
        actor_kind: AdminAuditActorKind::System,
        actor_admin_user_id: None,
        actor_ref: "system:provider-test".to_owned(),
        admin_request_id: Some(format!("request:{id}")),
        action: action.to_owned(),
        entity_kind: "provider_account".to_owned(),
        entity_ref: entity_ref.to_owned(),
        config_revision: None,
        changed_fields: vec!["provider_account".to_owned()],
        created_at: Utc::now(),
    }
}

struct ModelRequestSeed<'a> {
    request_id: &'a str,
    account_id: &'a str,
    provider_kind: &'a str,
    model: &'a str,
    total_tokens: i64,
    cost_amount: &'a str,
    started_at: chrono::DateTime<Utc>,
}

async fn seed_model_request(
    pool: &sqlx::PgPool,
    seed: ModelRequestSeed<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, downstream_committed_at, outcome, client_status_code, upstream_status_code, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_output_tokens, total_tokens, cost_source, cost_amount, cost_currency, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           $1, 'key-provider-account-test', 'responses', 'http_sse', $4, $3, $2, $4, 'http_sse', 1, 'sent', $7 + interval '1 second', 'succeeded', 200, 200, $5, 0, 0, 0, 0, $5, 'provider_reported', $6::numeric, 'USD', $7, $7 + interval '5 minutes', $7 + interval '1 second',
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(seed.request_id)
    .bind(seed.account_id)
    .bind(seed.provider_kind)
    .bind(seed.model)
    .bind(seed.total_tokens)
    .bind(seed.cost_amount)
    .bind(seed.started_at)
    .execute(pool)
    .await?;
    Ok(())
}

async fn current_revision(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
        .fetch_one(pool)
        .await
        .expect("load config revision")
}

async fn account_count(pool: &sqlx::PgPool, account_id: &str) -> i64 {
    sqlx::query_scalar("select count(*) from provider_accounts where id = $1")
        .bind(account_id)
        .fetch_one(pool)
        .await
        .expect("count provider account")
}

async fn account_group_ids(pool: &sqlx::PgPool, account_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "select account_group_id from account_group_accounts
         where provider_account_id = $1 order by account_group_id",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await
    .expect("load account groups")
}

async fn audit_count(pool: &sqlx::PgPool, request_id: &str) -> i64 {
    sqlx::query_scalar("select count(*) from admin_audit_events where admin_request_id = $1")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .expect("count audit events")
}

#[test]
fn provider_credentials_are_redacted_from_debug() {
    let secret = "secret-access-token";
    let object =
        JsonObject::try_from_value("credentials", json!({ "access_token": secret }), 256 * 1024)
            .expect("object is valid");
    assert!(!format!("{object:?}").contains(secret));
}

#[test]
fn imported_ready_account_passes_validation() {
    let imported = account("acct_ready_import", "user-ready-import");
    assert!(imported.validate().is_ok());
}

#[tokio::test]
async fn proxy_edit_preserves_an_inflight_token_refresh() {
    let Some(database) = TestDatabase::create("review_proxy_refresh").await else {
        return;
    };
    sqlx::query(
        "insert into outbound_proxies (id, name, proxy_url) values ('proxy_next', 'Next', $1)",
    )
    .bind("http://127.0.0.1:18080")
    .execute(&database.pool)
    .await
    .unwrap();
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let id = ProviderAccountId::new("acct_review_proxy").unwrap();
    let mut seed = account(id.as_str(), "review-proxy-user");
    seed.has_refresh_token = true;
    repository.insert_provider_account(seed).await.unwrap();
    let loaded = repository.load_current_credential(&id).await.unwrap();
    let refreshed = CredentialCasUpdate::new(
        id.clone(),
        loaded.account.revision(),
        ProviderAccountUpdate {
            account_id: id.clone(),
            name: loaded.account.name().to_owned(),
            email: loaded.account.email().map(str::to_owned),
            plan_type: loaded.account.plan_type().map(str::to_owned),
        },
        plaintext_credential("refreshed-marker"),
        true,
        Some(SystemTime::now() + Duration::from_secs(3600)),
        None,
    )
    .unwrap();
    admin_account_store(&database.pool)
        .update_account(
            UpdateAccount {
                platform_icon: None,
                name: None,
                notes: None,
                model_access: Default::default(),
                account_id: id.as_str().to_owned(),
                enabled: true,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: vec![],
                outbound_proxy: Some(gateway_admin::model::proxies::AccountProxySelection::Saved(
                    "proxy_next".to_owned(),
                )),
            },
            &MutationContext {
                actor: MutationActor::System,
                request_id: "review-proxy-change".to_owned(),
            },
        )
        .await
        .unwrap();
    let result = repository
        .compare_and_swap_credential(refreshed)
        .await
        .unwrap();
    let saved = repository.load_current_credential(&id).await.unwrap();
    let saved_new_token =
        saved.credential.expose_to_provider()["access_token"] == "refreshed-marker";
    database.close().await;
    assert!(
        matches!(result, CredentialCasOutcome::Updated(_)),
        "Changing only egress must preserve a refresh of unchanged OAuth credentials"
    );
    assert!(saved_new_token);
    assert_eq!(
        saved.account.outbound_proxy().unwrap().expose_url(),
        "http://127.0.0.1:18080/"
    );
}

#[tokio::test]
async fn account_import_settings_apply_atomically_to_new_and_existing_identities() {
    use gateway_admin::model::accounts::AccountImportSettings;
    use gateway_core::account::{AccountConcurrencyLimit, AccountWeight};
    const GROUP_ID: &str = "grp_00000000000000000000000000000091";
    let Some(database) = TestDatabase::create("import_settings").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_existing_settings", "existing-settings-user"))
        .await
        .expect("seed account");
    sqlx::query(
        "insert into account_groups (id, name, color, created_at, updated_at) values ($1, 'Import settings', '#2563EBFF', now(), now())",
    )
    .bind(GROUP_ID)
    .execute(&database.pool)
    .await
    .expect("seed group");
    let settings = AccountImportSettings {
        platform_icon: Some("DeepSeek".to_owned()),
        name: None,
        notes: Some("  批量新建\n团队备用  ".to_owned()),
        model_access: Default::default(),
        enabled: false,
        concurrency_limit: Some(AccountConcurrencyLimit::new(3).expect("concurrency")),
        rpm_limit: None,
        weight: AccountWeight::new(7).expect("weight"),
        group_ids: vec![AccountGroupId::new(GROUP_ID).expect("group ID")],
    };
    let result = repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: Some(settings.clone()),
            outbound_proxy: None,
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            accounts: vec![
                account("acct_new_settings", "new-settings-user"),
                account("acct_existing_candidate", "existing-settings-user"),
                account("acct_duplicate_candidate", "existing-settings-user"),
            ],
            audit: audit("audit_import_settings", "import", "provider_accounts"),
        })
        .await
        .expect("import with settings");
    assert_eq!(result.config_revision.get(), 2);
    for id in ["acct_new_settings", "acct_existing_settings"] {
        let row: (bool, Option<i64>, i16, Option<String>) = sqlx::query_as(
            "select enabled, concurrency_limit, weight, platform_icon from provider_accounts where id = $1",
        )
        .bind(id)
        .fetch_one(&database.pool)
        .await
        .expect("saved settings");
        assert_eq!(row, (false, Some(3), 7, Some("DeepSeek".to_owned())));
        assert_eq!(account_group_ids(&database.pool, id).await, [GROUP_ID]);
        assert_eq!(
            repository
                .load_provider_account(id)
                .await
                .unwrap()
                .unwrap()
                .summary
                .notes
                .as_deref(),
            Some("批量新建\n团队备用")
        );
    }
    let before = repository
        .load_provider_account("acct_existing_settings")
        .await
        .expect("existing account");
    for invalid_settings in [
        AccountImportSettings {
            group_ids: vec![
                AccountGroupId::new("grp_00000000000000000000000000000092").expect("missing group"),
            ],
            ..settings.clone()
        },
        AccountImportSettings {
            notes: Some("备".repeat(501)),
            platform_icon: Some("Gemini".to_owned()),
            ..settings
        },
    ] {
        let failed = repository
            .import_provider_accounts(ImportProviderAccounts {
                outbound_proxy: None,
                settings: Some(invalid_settings),
                scope: ProviderAccountAdminScope {
                    provider_kind: "openai".to_owned(),
                },
                accounts: vec![
                    account("acct_rollback_settings", "rollback-settings-user"),
                    account("acct_rollback_candidate", "existing-settings-user"),
                ],
                audit: audit(
                    "audit_import_settings_failed",
                    "import",
                    "provider_accounts",
                ),
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(current_revision(&database.pool).await, 2);
        assert_eq!(
            account_count(&database.pool, "acct_rollback_settings").await,
            0
        );
        assert_eq!(
            repository
                .load_provider_account("acct_existing_settings")
                .await
                .expect("unchanged account"),
            before
        );
        assert_eq!(
            account_group_ids(&database.pool, "acct_existing_settings").await,
            [GROUP_ID]
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<String>>(
                "select platform_icon from provider_accounts where id = 'acct_existing_settings'"
            )
            .fetch_one(&database.pool)
            .await
            .unwrap()
            .as_deref(),
            Some("DeepSeek")
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "select count(*) from admin_audit_events where id = 'audit_import_settings_failed'"
            )
            .fetch_one(&database.pool)
            .await
            .unwrap(),
            0
        );
    }
    database.close().await;
}

#[tokio::test]
async fn model_access_only_batch_update_preserves_other_settings_and_survives_reimport() {
    use gateway_core::account::{AccountModelAccess, AccountModelAccessMode};
    let Some(database) = TestDatabase::create("account_model_access").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut input = account("acct_model_access", "user-model-access");
    input.weight = gateway_core::account::AccountWeight::new(23).expect("weight");
    input.concurrency_limit = gateway_core::account::AccountConcurrencyLimit::new(7);
    repository
        .insert_provider_account(input.clone())
        .await
        .expect("insert");
    let policy = AccountModelAccess::new(
        AccountModelAccessMode::Allowlist,
        vec!["test-luna".to_owned()],
    )
    .expect("policy");
    let store = admin_account_store(&database.pool);
    let command = BatchUpdateAccounts {
        quota_settings: None,
        auto_use_quota_credits: None,
        account_ids: vec![input.id.clone()],
        enabled: None,
        concurrency_limit: None,
        rpm_limit: None,
        weight: None,
        group_ids: None,
        outbound_proxy: None,
        model_access: Some(policy.clone()),
    };
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "request_model_access".to_owned(),
    };
    store
        .batch_update_accounts(command.clone(), Default::default(), &context)
        .await
        .expect("update policy only");
    let loaded = repository
        .load_provider_account(&input.id)
        .await
        .expect("load")
        .expect("account");
    assert_eq!(loaded.summary.model_access, policy);
    assert_eq!(loaded.summary.credential_revision.get(), 1);
    assert_eq!(loaded.summary.weight, input.weight);
    assert_eq!(loaded.summary.concurrency_limit, input.concurrency_limit);
    assert_eq!(loaded.summary.enabled, input.enabled);
    input.name = "reimported".to_owned();
    repository
        .import_provider_accounts(ImportProviderAccounts {
            settings: None,
            outbound_proxy: None,
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            accounts: vec![input.clone()],
            audit: audit("audit_model_access", "import", &input.id),
        })
        .await
        .expect("reimport without policy");
    let loaded = repository
        .load_provider_account(&input.id)
        .await
        .expect("load")
        .expect("account");
    assert_eq!(loaded.summary.model_access, policy);
    store
        .batch_update_accounts(
            BatchUpdateAccounts {
                model_access: Some(AccountModelAccess::all()),
                ..command
            },
            Default::default(),
            &context,
        )
        .await
        .expect("explicit reset");
    let loaded = repository
        .load_provider_account(&input.id)
        .await
        .expect("load")
        .expect("account");
    assert_eq!(loaded.summary.model_access, AccountModelAccess::all());
    database.close().await;
}

#[tokio::test]
async fn connection_configuration_update_preserves_credential_health() {
    let Some(database) = TestDatabase::create("connection_configuration_health").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    const ID: &str = "acct_transport_health";
    repository
        .insert_provider_account(account(ID, "transport-health-user"))
        .await
        .unwrap();
    sqlx::query("update provider_accounts set credential_state = 'expired', last_error_reason = 'credential_expired', last_error_message = 'test expiration' where id = $1")
        .bind(ID).execute(&database.pool).await.unwrap();
    let before: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ID)
            .fetch_one(&database.pool)
            .await
            .unwrap();
    let mut credential = credential_update(ID, 1, "same-secret");
    credential.preserve_credential_state = true;
    credential.preserve_profile = true;
    credential.preserve_access_token_expiry = true;
    repository
        .rotate_provider_account(RotateProviderAccount {
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            profile: profile(ID, "must not replace name"),
            replacement_identity: None,
            credential,
            settings: None,
            audit: audit("audit_transport_health", "rotate", ID),
        })
        .await
        .unwrap();
    let after: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ID)
            .fetch_one(&database.pool)
            .await
            .unwrap();
    for field in [
        "name",
        "credential_state",
        "credential_observed_at",
        "access_token_expires_at",
        "last_error_reason",
        "last_error_message",
    ] {
        assert_eq!(
            after[field], before[field],
            "configuration update changed {field}"
        );
    }
    assert_eq!(after["credential_revision"], 2);
    database.close().await;
}

#[tokio::test]
async fn disabling_quota_credits_revokes_credit_only_access_even_with_a_late_observation() {
    let Some(database) = TestDatabase::create("quota_credit_policy").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let input = account("acct_credit_policy", "user-credit-policy");
    repository
        .insert_provider_account(input.clone())
        .await
        .expect("insert");
    let id = ProviderAccountId::new(input.id.clone()).expect("id");
    let before = repository.get_account(&id).await.unwrap().unwrap();
    assert!(!before.auto_use_quota_credits());
    let admin = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "quota_credits".into(),
    };
    let set_policy = async |enabled| {
        let command = BatchUpdateAccounts {
            account_ids: vec![input.id.clone()],
            quota_settings: None,
            auto_use_quota_credits: Some(enabled),
            enabled: None,
            concurrency_limit: None,
            rpm_limit: None,
            weight: None,
            model_access: None,
            group_ids: None,
            outbound_proxy: None,
        };
        admin
            .batch_update_accounts(command, Default::default(), &context)
            .await
            .unwrap();
    };
    let observe = async |state: QuotaState| {
        let observation = QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: id.clone(),
            expected_revision: before.revision(),
            quota: OpaqueProviderData::new(Default::default()),
            observed_at: state.observed_at().unwrap(),
            state,
        };
        assert_eq!(
            repository
                .compare_and_swap_quota(observation)
                .await
                .unwrap(),
            QuotaWriteOutcome::Updated
        );
    };
    let access = async || {
        repository
            .get_account(&id)
            .await
            .unwrap()
            .unwrap()
            .quota()
            .access()
    };

    set_policy(true).await;
    observe(QuotaState::credits_only(SystemTime::now(), None)).await;
    assert_eq!(access().await, QuotaAccessState::Allowed);

    set_policy(false).await;
    assert_eq!(access().await, QuotaAccessState::Exhausted);
    observe(QuotaState::credits_only(SystemTime::now(), None)).await;
    assert_eq!(access().await, QuotaAccessState::Exhausted);

    set_policy(true).await;
    assert_eq!(access().await, QuotaAccessState::Exhausted);
    observe(QuotaState::allowed(SystemTime::now())).await;
    set_policy(false).await;
    assert_eq!(access().await, QuotaAccessState::Allowed);
    database.close().await;
}
