//! 验证账号授权回执的并发幂等、事务回滚与过期清理

use chrono::SubsecRound;
use gateway_admin::model::provider_credentials::CredentialChange;
use gateway_admin::model::provider_credentials::{
    AuthorizationReceiptKey, PreparedCredentialRotationFacts,
};

use super::{
    admin_adapter::{command, credential},
    *,
};

#[tokio::test]
async fn authorization_persists_an_unnamed_account_with_its_email() {
    let Some(database) = TestDatabase::create("authorization_unnamed").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let mut prepared = credential("acct_unnamed", "unnamed-user");
    prepared.name.clear();
    prepared.email = Some("identity@example.com".into());
    let (authorization, context) = command(prepared);
    let result = store
        .commit_authorization(authorization, &context)
        .await
        .unwrap();
    let account = store
        .load_account(
            result.result.account_id.as_str(),
            AccountRuntimeSnapshot::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.account.name, "");
    assert_eq!(
        account.account.email.as_deref(),
        Some("identity@example.com")
    );
    database.close().await;
}

#[tokio::test]
async fn authorization_preserves_saved_proxy_capacity_across_pending_storage() {
    use gateway_core::account::OutboundProxy;

    let Some(database) = TestDatabase::create("authorization_proxy_snapshot").await else {
        return;
    };
    let proxy_url = "socks5h://proxy.example.invalid:1080";
    let proxy_id = "proxy_synthetic";
    sqlx::query(
        "insert into outbound_proxies (id, name, proxy_url, enabled, max_websocket_connections) \
         values ($1, 'Synthetic proxy', $2, true, 16)",
    )
    .bind(proxy_id)
    .bind(proxy_url)
    .execute(&database.pool)
    .await
    .unwrap();
    let (mut authorization, context) = command(credential("acct_proxy_test", "synthetic-user"));
    let pending = authorization
        .pending
        .with_outbound_proxy(Some(
            OutboundProxy::parse(proxy_url)
                .unwrap()
                .with_max_websocket_connections(16),
        ))
        .with_outbound_proxy_id(Some(proxy_id.into()));
    authorization.pending = PendingAuthorizationMutation::from_storage_v1(
        serde_json::Value::Object(pending.to_storage_v1()),
    )
    .unwrap();
    if let AuthorizationCredentialCommit::Create(credential) = &mut authorization.credential {
        credential.outbound_proxy = authorization.pending.outbound_proxy().cloned();
    }
    let store = admin_account_store(&database.pool);
    let committed = store
        .commit_authorization(authorization, &context)
        .await
        .expect("unchanged saved proxy must not cause an authorization conflict");
    let saved_proxy: Option<String> =
        sqlx::query_scalar("select outbound_proxy_id from provider_accounts where id = $1")
            .bind(committed.result.account_id.as_str())
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(saved_proxy.as_deref(), Some(proxy_id));
    database.close().await;
}

#[tokio::test]
async fn authorization_rejects_a_saved_proxy_that_changed_after_start() {
    use gateway_admin::ports::store::AdminStoreErrorKind;
    use gateway_core::account::OutboundProxy;

    let Some(database) = TestDatabase::create("authorization_proxy_changed").await else {
        return;
    };
    let proxy_url = "socks5h://proxy.example.invalid:1080";
    let proxy_id = "proxy_synthetic";
    sqlx::query(
        "insert into outbound_proxies (id, name, proxy_url, enabled, max_websocket_connections) \
         values ($1, 'Synthetic proxy', $2, true, 16)",
    )
    .bind(proxy_id)
    .bind(proxy_url)
    .execute(&database.pool)
    .await
    .unwrap();
    let store = admin_account_store(&database.pool);
    for (current_url, limit, enabled, expected) in [
        (
            "socks5h://other.example.invalid:1080",
            16_i64,
            true,
            AdminStoreErrorKind::StaleRevision,
        ),
        (proxy_url, 17, true, AdminStoreErrorKind::StaleRevision),
        (proxy_url, 16, false, AdminStoreErrorKind::Conflict),
    ] {
        sqlx::query(
            "update outbound_proxies set proxy_url=$2, max_websocket_connections=$3, enabled=$4 where id=$1",
        )
        .bind(proxy_id)
        .bind(current_url)
        .bind(limit)
        .bind(enabled)
        .execute(&database.pool)
        .await
        .unwrap();
        let (mut authorization, context) = command(credential("acct_proxy_test", "synthetic-user"));
        let pending = authorization
            .pending
            .with_outbound_proxy(Some(
                OutboundProxy::parse(proxy_url)
                    .unwrap()
                    .with_max_websocket_connections(16),
            ))
            .with_outbound_proxy_id(Some(proxy_id.into()));
        authorization.pending = PendingAuthorizationMutation::from_storage_v1(
            serde_json::Value::Object(pending.to_storage_v1()),
        )
        .unwrap();
        let receipt_key = authorization.key.clone();
        let error = store
            .commit_authorization(authorization, &context)
            .await
            .expect_err("changed or disabled proxy must fail closed");
        assert_eq!(error.kind(), expected);
        assert!(
            store
                .authorization_receipt(&receipt_key)
                .await
                .unwrap()
                .is_none()
        );
    }
    let accounts: i64 = sqlx::query_scalar("select count(*) from provider_accounts")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(accounts, 0);
    database.close().await;
}

#[tokio::test]
async fn concurrent_authorization_retries_share_one_account_write_and_one_receipt() {
    let Some(database) = TestDatabase::create("authorization_receipt_race").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let (authorization, context) = command(credential("acct_receipt", "receipt-user"));
    let key = authorization.key.clone();
    let (first, second) = tokio::join!(
        store.commit_authorization(authorization.clone(), &context),
        store.commit_authorization(authorization, &context)
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(first.result, second.result);
    assert!(matches!(
        (first.change, second.change),
        (Some(CredentialChange::Created), None) | (None, Some(CredentialChange::Created))
    ));
    assert_eq!(first.result.credential_revision.unwrap().get(), 1);
    let counts: (i64, i64, i64) = sqlx::query_as("select (select count(*) from provider_accounts), (select count(*) from admin_audit_events where action='authorize'), (select count(*) from provider_authorization_receipts)")
        .fetch_one(&database.pool).await.unwrap();
    assert_eq!(counts, (1, 1, 1));
    let restarted = admin_account_store(&database.pool);
    assert_eq!(
        restarted.authorization_receipt(&key).await.unwrap(),
        Some(first.result.clone())
    );
    let outsider = MutationContext {
        actor: MutationActor::AdminApiKey,
        request_id: "different-owner".into(),
    };
    // 相同 flow 的另一身份不能读取账号结果，也不能另行提交同一个授权
    let (mut foreign, _) = command(credential("acct_foreign", "foreign-user"));
    foreign.key = key.clone();
    assert!(
        restarted
            .commit_authorization(foreign, &outsider)
            .await
            .is_err()
    );
    let stored: String =
        sqlx::query_scalar("select to_jsonb(r)::text from provider_authorization_receipts r")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert!(!stored.contains("access_token") && !stored.contains("test-only"));
    database.close().await;
}

#[tokio::test]
async fn a_receipt_failure_rolls_back_accounts_audit_and_config_revision() {
    let Some(database) = TestDatabase::create("authorization_receipt_failure").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let before = current_revision(&database.pool).await;
    sqlx::query(
        "alter table provider_authorization_receipts add constraint fail_receipt check (false)",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let (command, context) = command(credential("acct_rollback", "rollback-user"));
    assert!(
        store
            .commit_authorization(command.clone(), &context)
            .await
            .is_err()
    );
    assert_eq!(current_revision(&database.pool).await, before);
    let counts: (i64, i64, i64) = sqlx::query_as("select (select count(*) from provider_accounts), (select count(*) from admin_audit_events), (select count(*) from provider_authorization_receipts)").fetch_one(&database.pool).await.unwrap();
    assert_eq!(counts, (0, 0, 0));
    assert!(
        store
            .authorization_receipt(&command.key)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("alter table provider_authorization_receipts drop constraint fail_receipt")
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(
        store
            .commit_authorization(command, &context)
            .await
            .unwrap()
            .change
            .is_some()
    );
    database.close().await;
}

#[tokio::test]
async fn expired_receipts_are_unreadable_and_reclaimed_without_removing_accounts() {
    let Some(database) = TestDatabase::create("authorization_receipt_expiry").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let (authorization, context) = command(credential("acct_expired", "expired-user"));
    let key = authorization.key.clone();
    store
        .commit_authorization(authorization, &context)
        .await
        .unwrap();
    sqlx::query("update provider_authorization_receipts set created_at=now()-interval '25 hours', expires_at=now()-interval '1 hour'")
        .execute(&database.pool).await.unwrap();
    assert!(store.authorization_receipt(&key).await.unwrap().is_none());
    let (next, context) = command(credential("acct_next", "next-user"));
    let current = next.key.clone();
    let committed = store.commit_authorization(next, &context).await.unwrap();
    assert_eq!(
        store.authorization_receipt(&current).await.unwrap(),
        Some(committed.result)
    );
    let counts: (i64, i64) = sqlx::query_as("select (select count(*) from provider_accounts), (select count(*) from provider_authorization_receipts)")
        .fetch_one(&database.pool).await.unwrap();
    assert_eq!(counts, (2, 1));
    database.close().await;
}

fn reauthorization(
    id: &ProviderAccountId,
    context: &MutationContext,
    flow_id: &str,
    replacement_identity: Option<ProviderAccountIdentity>,
) -> AuthorizationCommit {
    AuthorizationCommit {
        key: AuthorizationReceiptKey::new(ProviderKind::new("openai").unwrap(), flow_id, context)
            .unwrap(),
        pending: PendingAuthorizationMutation::new(
            ProviderKind::new("openai").unwrap(),
            AuthorizationMutationTarget::Reauthorize {
                account_id: id.clone(),
            },
            AuthorizationOwnerBinding::from_context(context),
        ),
        settings: None,
        credential: AuthorizationCredentialCommit::Reauthorize(Box::new(
            PreparedCredentialRotationFacts {
                account_id: id.clone(),
                provider_kind: ProviderKind::new("openai").unwrap(),
                expected_credential_revision: gateway_admin::model::Revision::new(1).unwrap(),
                replacement_identity,
                name: "remote profile".into(),
                email: Some("new@example.com".into()),
                plan_type: Some("plus".into()),
                preserve_profile: false,
                preserve_catalog_etag: None,
                preserve_credential_state: false,
                preserve_access_token_expiry: false,
                provider_material: ProviderDocument::new(OpaqueProviderData::new(
                    json!({"access_token":"rotated-test-only"})
                        .as_object()
                        .unwrap()
                        .clone(),
                )),
                has_refresh_token: false,
                access_token_expires_at: None,
                next_refresh_at: None,
            },
        )),
    }
}

#[tokio::test]
async fn reauthorization_keeps_disabled_account_quota_only_for_the_same_identity() {
    let Some(database) = TestDatabase::create("reauthorization_quota").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for (slot, replacement) in [
        ("acct_same", None),
        (
            "acct_rebound",
            Some(ProviderAccountIdentity::new(
                "new-user".into(),
                Some("new-workspace".into()),
            )),
        ),
    ] {
        let mut input = credential(slot, slot);
        input.enabled = false;
        let (seed, context) = command(input);
        let id = store
            .commit_authorization(seed, &context)
            .await
            .unwrap()
            .result
            .account_id;
        let observed_at = SystemTime::from(Utc::now().round_subsecs(6));
        let reset_at = Utc::now() + TimeDelta::days(2);
        let weekly = json!({"rate_limit":{"secondary_window":{
            "used_percent":42, "limit_window_seconds":604800, "reset_at":reset_at.timestamp()
        }}});
        let observation = QuotaObservation {
            account_id: id.clone(),
            expected_revision: CredentialRevision::new(1).unwrap(),
            quota: OpaqueProviderData::new(weekly.as_object().unwrap().clone()),
            observed_at,
            state: QuotaState::allowed(observed_at),
            expected_connection: None,
            merge_base: None,
            quota_pause: None,
            plan_type: None,
        };
        assert_eq!(
            repository
                .compare_and_swap_quota(observation.clone())
                .await
                .unwrap(),
            QuotaWriteOutcome::Updated
        );
        let same_identity = replacement.is_none();
        store
            .commit_authorization(reauthorization(&id, &context, slot, replacement), &context)
            .await
            .unwrap();
        let account = repository.get_account(&id).await.unwrap().unwrap();
        assert!(!account.enabled());
        assert_eq!(account.email(), Some("new@example.com"));
        assert_eq!(
            repository
                .compare_and_swap_quota(observation.clone())
                .await
                .unwrap(),
            QuotaWriteOutcome::Conflict
        );
        let mut snapshots = repository
            .get_quotas(std::slice::from_ref(&id))
            .await
            .unwrap();
        if same_identity {
            let current = snapshots
                .pop()
                .expect("same quota window after reauthorization");
            assert_eq!(current.expected_revision, account.revision());
            assert_eq!(current.observed_at, observed_at);
            assert_eq!(current.quota, observation.quota);
        } else {
            assert!(snapshots.is_empty());
            assert_eq!(account.quota(), QuotaState::unknown());
        }
    }
    database.close().await;
}

#[tokio::test]
async fn reauthorization_carries_a_verified_catalog_to_the_new_revision() {
    let Some(database) = TestDatabase::create("reauthorize_catalog").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    let (seed, context) = command(credential("acct_reauthorize", "verified-user"));
    let id = store
        .commit_authorization(seed, &context)
        .await
        .unwrap()
        .result
        .account_id;
    let original = repo.get_account(&id).await.unwrap().unwrap();
    let catalog = gateway_core::account::AccountCatalogObservation {
        account_id: id.clone(),
        revision: original.revision(),
        plan: original.plan_type().map(str::to_owned),
        etag: Some("registration".into()),
        observed_at: SystemTime::UNIX_EPOCH,
    };
    assert!(
        repo.save_account_catalog(&catalog, b"models")
            .await
            .unwrap()
    );
    let mut authorization = reauthorization(&id, &context, "verified-flow", None);
    let AuthorizationCredentialCommit::Reauthorize(facts) = &mut authorization.credential else {
        unreachable!()
    };
    facts.preserve_catalog_etag = catalog.etag.clone();
    facts.preserve_profile = true;
    store
        .commit_authorization(authorization, &context)
        .await
        .unwrap();
    let catalogs = repo
        .load_account_catalogs(original.provider())
        .await
        .unwrap();
    assert_eq!(catalogs[0].accounts[0].revision.get(), 2);
    assert_eq!(catalogs[0].accounts[0].observed_at, catalog.observed_at);
    assert_eq!(catalogs[0].document.as_ref(), b"models");
    database.close().await;
}

#[tokio::test]
async fn reauthorization_replay_keeps_the_committed_revision_and_later_profile_edits() {
    let Some(database) = TestDatabase::create("reauthorization_receipt").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let (seed, context) = command(credential("acct_reauthorize", "reauthorize-user"));
    let receipt = store.commit_authorization(seed, &context).await.unwrap();
    let id = receipt.result.account_id.clone();
    let command = reauthorization(
        &id,
        &context,
        "reauthorize-flow",
        Some(ProviderAccountIdentity::new(
            "new-user".into(),
            Some("new-workspace".into()),
        )),
    );
    let rename = UpdateAccount {
        platform_icon: None,
        account_id: id.to_string(),
        name: Some("renamed team".to_owned()),
        notes: None,
        enabled: true,
        concurrency_limit: None,
        per_key_concurrency_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        model_access: None,
        group_ids: vec![],
        outbound_proxy: None,
    };
    store
        .update_account(rename.clone(), &context)
        .await
        .unwrap();
    let committed = store
        .commit_authorization(command.clone(), &context)
        .await
        .unwrap();
    let account = store
        .load_account(id.as_str(), Default::default())
        .await
        .unwrap()
        .unwrap()
        .account;
    assert_eq!(account.name, "renamed team");
    assert_eq!(account.email.as_deref(), Some("new@example.com"));
    assert_eq!(
        account.upstream_account_id.as_deref(),
        Some("new-workspace")
    );
    store
        .update_account(
            UpdateAccount {
                name: Some("later profile".to_owned()),
                ..rename
            },
            &context,
        )
        .await
        .unwrap();
    let replayed = store
        .commit_authorization(command.clone(), &context)
        .await
        .unwrap();
    assert!(replayed.change.is_none());
    assert_eq!(replayed.result, committed.result);
    let account: (String, i64) =
        sqlx::query_as("select name, credential_revision from provider_accounts where id=$1")
            .bind(id.as_str())
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(account, ("later profile".into(), 2));
    let outsider = MutationContext {
        actor: MutationActor::AdminApiKey,
        request_id: "outsider".into(),
    };
    let key = AuthorizationReceiptKey::new(
        ProviderKind::new("openai").unwrap(),
        "reauthorize-flow",
        &outsider,
    )
    .unwrap();
    assert!(store.authorization_receipt(&key).await.is_err());
    let another = AuthorizationReceiptKey::new(
        ProviderKind::new("other").unwrap(),
        "reauthorize-flow",
        &context,
    )
    .unwrap();
    assert!(
        store
            .authorization_receipt(&another)
            .await
            .unwrap()
            .is_none()
    );
    database.close().await;
}
