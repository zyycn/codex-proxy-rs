//! Core 账号列表的冻结范围与实时启停过滤

use super::*;

#[tokio::test]
async fn quota_activity_uses_successful_generation_completion_after_each_snapshot() {
    use gateway_core::account::QuotaObservationVersion;
    let Some(database) = TestDatabase::create("quota_generation_activity").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    let start = Utc::now() - TimeDelta::minutes(10);
    let mut snapshots = Vec::new();
    for (name, operation, outcome, offset_ms) in [
        ("acct_active", "generate", "succeeded", 500),
        ("acct_observed", "generate", "succeeded", 1000),
        ("acct_count", "count_tokens", "succeeded", 0),
        ("acct_failed", "generate", "failed", 0),
    ] {
        seed_model_request(
            &database.pool,
            ModelRequestSeed {
                request_id: name,
                account_id: name,
                provider_kind: "antigravity",
                model: "fixture-model",
                total_tokens: 5,
                cost_amount: "0",
                started_at: start,
            },
        )
        .await
        .unwrap();
        sqlx::query("update model_requests set operation=$2, outcome=$3 where id=$1")
            .bind(name)
            .bind(operation)
            .bind(outcome)
            .execute(&database.pool)
            .await
            .unwrap();
        snapshots.push(QuotaObservationVersion {
            account_id: ProviderAccountId::new(name).unwrap(),
            credential_revision: CredentialRevision::new(1).unwrap(),
            observed_at: (start + TimeDelta::milliseconds(offset_ms)).into(),
        });
    }
    super::super::drain_analytics(&database.pool).await;
    assert_eq!(
        repo.accounts_used_since_quota(&snapshots).await.unwrap(),
        vec![ProviderAccountId::new("acct_active").unwrap()]
    );
    let active = &snapshots[0];
    assert!(
        repo.models_used_since(
            &active.account_id,
            &["fixture-model".into()],
            active.observed_at
        )
        .await
        .unwrap()
    );
    assert!(
        !repo
            .models_used_since(
                &active.account_id,
                &["other-model".into()],
                active.observed_at
            )
            .await
            .unwrap()
    );
    assert!(
        !repo
            .models_used_since(
                &snapshots[3].account_id,
                &["fixture-model".into()],
                active.observed_at
            )
            .await
            .unwrap()
    );
    database.close().await;
}

#[tokio::test]
async fn scoped_account_list_empty_scope_does_not_use_database() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test:test@localhost/test")
        .expect("lazy database pool");
    pool.close().await;
    let repository = PgProviderAccountRepository::new(pool);
    let provider = ProviderKind::new("openai").expect("provider kind");

    assert!(repository.get_accounts(&[]).await.unwrap().is_empty());
    assert!(
        repository
            .load_credentials(&provider, &[])
            .await
            .unwrap()
            .into_complete()
            .unwrap()
            .is_empty()
    );
    let id = ProviderAccountId::new("acct_closed").unwrap();
    let error = repository
        .load_credentials(&provider, &[(&id, CredentialRevision::new(1).unwrap())])
        .await
        .expect_err("pool failure cannot be attributed to an account");
    assert_eq!(
        error.kind(),
        gateway_core::error::StoreErrorKind::Unavailable
    );
    assert!(
        repository
            .list_for_provider_accounts(&provider, &[])
            .await
            .expect("empty scope without a database connection")
            .is_empty()
    );
    let omissions = gateway_core::account::AccountCatalogOmissions {
        documents: vec![[1; 32]],
        exceptions: Vec::new(),
        as_of: SystemTime::now(),
    };
    assert!(
        repository
            .list_catalog_candidates(&provider, &[], &omissions)
            .await
            .expect("empty catalog scope without a database connection")
            .is_empty()
    );
}

#[tokio::test]
async fn scheduling_reads_bound_pool_and_query_wait_and_recover_after_unlock() {
    let Some(database) = TestDatabase::create("scheduling_wait").await else {
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(500))
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let repository = PgProviderAccountRepository::new(pool.clone());
    repository
        .insert_provider_account(account("acct_wait", "wait"))
        .await
        .unwrap();
    let accounts = [ProviderAccountId::new("acct_wait").unwrap()];
    let provider = ProviderKind::new("openai").unwrap();
    let mut transaction = database.pool.begin().await.unwrap();
    sqlx::query("lock table provider_accounts in access exclusive mode")
        .execute(&mut *transaction)
        .await
        .unwrap();
    let read = || repository.list_for_provider_accounts(&provider, &accounts);
    let results = tokio::time::timeout(
        Duration::from_secs(3),
        futures::future::join(read(), read()),
    )
    .await
    .expect("a blocked table must not hold candidates indefinitely");
    for result in [results.0, results.1] {
        assert_eq!(
            result.unwrap_err().kind(),
            gateway_core::error::StoreErrorKind::Unavailable
        );
    }
    transaction.rollback().await.unwrap();
    assert_eq!(read().await.unwrap()[0].id(), &accounts[0]);
    pool.close().await;
    database.close().await;
}

#[tokio::test]
async fn credential_batches_preserve_order_duplicates_provider_and_revision() {
    use gateway_core::error::StoreErrorKind;

    let Some(database) = TestDatabase::create("credential_batches").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut disabled = account("acct_batch_z", "batch-z");
    disabled.enabled = false;
    disabled.provider_credentials_json = credential_json("disabled-marker");
    let mut other = account("acct_batch_other", "batch-other");
    other.provider_kind = "xai".to_owned();
    for fixture in [disabled, account("acct_batch_a", "batch-a"), other] {
        repository.insert_provider_account(fixture).await.unwrap();
    }
    let [first, last, other, missing] = [
        "acct_batch_a",
        "acct_batch_z",
        "acct_batch_other",
        "acct_batch_missing",
    ]
    .map(|id| ProviderAccountId::new(id).unwrap());
    let provider = ProviderKind::new("openai").unwrap();
    let revision = CredentialRevision::new(1).unwrap();
    let mut selected = vec![(&last, revision); 129];
    selected[1] = (&first, revision);
    let loaded = repository
        .load_credentials(&provider, &selected)
        .await
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(loaded.len(), selected.len());
    for (loaded, (id, expected)) in loaded.iter().zip(&selected) {
        assert_eq!(loaded.account.id(), *id);
        assert_eq!(loaded.account.revision(), *expected);
        let marker = if *id == &last {
            "disabled-marker"
        } else {
            "initial-secret"
        };
        assert!(loaded.credential == plaintext_credential(marker));
    }
    selected[128] = (&last, revision.next().unwrap());
    let partial = repository
        .load_credentials(&provider, &selected)
        .await
        .unwrap();
    assert_eq!(partial.loaded, loaded[..128]);
    let error = partial.into_complete().expect_err("stale duplicate");
    assert_eq!(error.kind(), StoreErrorKind::Conflict);
    for rejected in [&other, &missing] {
        let partial = repository
            .load_credentials(
                &provider,
                &[(&first, revision), (rejected, revision), (&last, revision)],
            )
            .await
            .unwrap();
        assert_eq!(partial.loaded, loaded[1..2]);
        let error = partial
            .into_complete()
            .expect_err("out-of-scope or missing account must fail the batch");
        assert_eq!(error.kind(), StoreErrorKind::InvalidData);
    }
    let partial = repository
        .load_credentials(&provider, &[(&first, revision), (&missing, revision)])
        .await
        .unwrap();
    assert_eq!(partial.loaded, loaded[1..2]);
    assert_eq!(
        partial.first_error.unwrap().kind(),
        StoreErrorKind::InvalidData
    );
    let partial = repository
        .load_credentials(
            &provider,
            &[(&first, revision.next().unwrap()), (&missing, revision)],
        )
        .await
        .unwrap();
    assert!(partial.loaded.is_empty());
    assert_eq!(
        partial.first_error.unwrap().kind(),
        StoreErrorKind::Conflict
    );
    database.close().await;
}

#[tokio::test]
async fn candidates_and_credentials_follow_account_changes_without_rotation() {
    let Some(database) = TestDatabase::create("account_live_facts").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    let mut fixture = account("acct_live_facts", "live-facts");
    fixture.has_refresh_token = true;
    fixture.access_token_expires_at = Some(Utc::now() + TimeDelta::minutes(1));
    repo.insert_provider_account(fixture).await.unwrap();
    let id = ProviderAccountId::new("acct_live_facts").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let ids = std::slice::from_ref(&id);
    let initial = repo
        .list_for_provider_accounts(&provider, ids)
        .await
        .unwrap();
    let revision = initial[0].revision();
    assert_eq!(initial[0].notes(), None);
    assert_eq!(initial[0].last_error_message(), None);

    sqlx::query("update provider_accounts set notes = 'revised notes' where id = $1")
        .bind(id.as_str())
        .execute(&database.pool)
        .await
        .unwrap();
    let now = SystemTime::now();
    repo.apply_state_change(AccountStateChange {
        account_id: id.clone(),
        expected_revision: revision,
        credential_state: CredentialState::Ready,
        observed_at: now,
        error_reason: Some(AccountErrorReason::AccessTokenExpired),
        message: Some("refresh pending".to_owned()),
    })
    .await
    .unwrap();

    let current = repo.get_account(&id).await.unwrap().unwrap();
    assert_eq!(current.revision(), revision);
    assert_eq!(current.notes(), Some("revised notes"));
    assert_eq!(
        current.last_error_reason(),
        Some(AccountErrorReason::AccessTokenExpired)
    );
    assert_eq!(current.last_error_message(), Some("refresh pending"));
    let scoped = repo
        .list_for_provider_accounts(&provider, ids)
        .await
        .unwrap();
    assert_eq!(scoped, std::slice::from_ref(&current));
    let single = repo.load_credential(&id, revision).await.unwrap();
    assert_eq!(single.account, current);
    let batch = repo
        .load_credentials(&provider, &[(&id, revision)])
        .await
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(batch, std::slice::from_ref(&single));
    let refresh = repo
        .list_refresh_candidates(ProviderRefreshQuery::new(
            provider,
            now + Duration::from_secs(300),
            now,
            now,
            NonZeroU32::new(1).unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(refresh, batch);
    database.close().await;
}

#[tokio::test]
async fn scoped_account_list_filters_ids_provider_and_live_enabled_state() {
    let Some(database) = TestDatabase::create("scoped_account_list").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let first = account("acct_scope_a", "scope-a");
    let last = account("acct_scope_z", "scope-z");
    let outside = account("acct_scope_outside", "scope-outside");
    let mut disabled = account("acct_scope_disabled", "scope-disabled");
    disabled.enabled = false;
    let mut other_provider = account("acct_scope_other_provider", "scope-other-provider");
    other_provider.provider_kind = "xai".to_owned();
    for fixture in [first, last, outside, disabled, other_provider] {
        repository
            .insert_provider_account(fixture)
            .await
            .expect("seed scoped account list");
    }
    let provider = ProviderKind::new("openai").expect("provider kind");
    let account_ids = [
        "acct_scope_z",
        "acct_scope_disabled",
        "acct_scope_other_provider",
        "acct_scope_z",
        "acct_scope_missing",
        "acct_scope_a",
    ]
    .map(|id| ProviderAccountId::new(id).expect("account id"));

    let mut selected = repository.get_accounts(&account_ids).await.unwrap();
    selected.sort_unstable_by(|left, right| left.id().cmp(right.id()));
    assert_eq!(
        selected
            .iter()
            .map(|account| (account.id().as_str(), account.enabled()))
            .collect::<Vec<_>>(),
        [
            ("acct_scope_a", true),
            ("acct_scope_disabled", false),
            ("acct_scope_other_provider", true),
            ("acct_scope_z", true),
        ]
    );
    let scoped = repository
        .list_for_provider_accounts(&provider, &account_ids)
        .await
        .expect("load scoped account list");
    assert_eq!(
        scoped
            .iter()
            .map(|account| account.id().as_str())
            .collect::<Vec<_>>(),
        ["acct_scope_a", "acct_scope_z"]
    );
    let full_pool = repository
        .list_for_provider(&provider, false)
        .await
        .expect("load full provider pool");
    assert_eq!(
        full_pool
            .iter()
            .map(|account| account.id().as_str())
            .collect::<Vec<_>>(),
        ["acct_scope_a", "acct_scope_outside", "acct_scope_z"]
    );
    let maintenance = repository
        .list_for_provider(&provider, true)
        .await
        .expect("load provider accounts for maintenance");
    assert_eq!(
        maintenance
            .iter()
            .map(|account| account.id().as_str())
            .collect::<Vec<_>>(),
        [
            "acct_scope_a",
            "acct_scope_disabled",
            "acct_scope_outside",
            "acct_scope_z"
        ]
    );
    let all = repository
        .list_provider_accounts(None, true)
        .await
        .expect("load administrative account list");
    assert_eq!(all.len(), 5);
    assert!(all.iter().any(|account| !account.enabled));
    assert!(all.iter().any(|account| account.provider_kind == "xai"));

    let disabled_id = ProviderAccountId::new("acct_scope_disabled").expect("disabled account id");
    let enabled_id = ProviderAccountId::new("acct_scope_a").expect("enabled account id");
    repository
        .set_enabled(&enabled_id, false)
        .await
        .expect("disable an account between scoped reads");
    repository
        .set_enabled(&disabled_id, true)
        .await
        .expect("enable an account between scoped reads");
    let changed = repository
        .list_for_provider_accounts(&provider, &account_ids)
        .await
        .expect("reload scoped account list after enabled state changes");
    assert_eq!(
        changed
            .iter()
            .map(|account| account.id().as_str())
            .collect::<Vec<_>>(),
        ["acct_scope_disabled", "acct_scope_z"]
    );
    for id in [&enabled_id, &disabled_id] {
        let current = repository.get_account(id).await.unwrap().unwrap();
        let loaded = repository
            .load_credential(id, current.revision())
            .await
            .unwrap();
        assert_eq!(current, loaded.account);
        assert_eq!(changed.contains(&current), current.enabled());
    }
    let missing = ProviderAccountId::new("acct_scope_missing").unwrap();
    assert!(repository.get_account(&missing).await.unwrap().is_none());
    database.close().await;
}

#[tokio::test]
async fn bulk_catalog_restore_keeps_ten_thousand_owners_and_fences_late_writes() {
    use gateway_core::account::{AccountCatalogObservation, CredentialRevision};
    let Some(database) = TestDatabase::create("account_catalog_bulk").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    sqlx::query("insert into provider_accounts (id,provider_kind,name,authentication_kind,provider_credentials_json,has_refresh_token,credential_state,credential_observed_at,created_at,updated_at,plan_type)
        select 'acct_'||i,'openai','source '||i,'oauth','{}',false,'ready',now(),now(),now(),'pro' from generate_series(1,10000) i").execute(&database.pool).await.unwrap();
    let observation = AccountCatalogObservation {
        account_id: ProviderAccountId::new("acct_1").unwrap(),
        revision: CredentialRevision::new(1).unwrap(),
        observed_at: std::time::SystemTime::now(),
        etag: Some("v1".into()),
        plan: Some("pro".into()),
    };
    let document = vec![b'x'; 64 * 1024];
    assert!(
        repo.save_account_catalog(&observation, &document)
            .await
            .unwrap()
    );
    sqlx::query("insert into provider_account_model_catalogs (account_id,credential_revision,plan_type,observed_at,document)
        select a.id,1,'pro',now(),c.document from provider_accounts a cross join provider_account_model_catalogs c where a.id<>'acct_1'").execute(&database.pool).await.unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let start = std::time::Instant::now();
    let group = repo.load_account_catalogs(&provider).await.unwrap();
    eprintln!(
        "catalog bulk restore: 10000 accounts, {} documents, {} ms",
        group.len(),
        start.elapsed().as_millis()
    );
    assert_eq!(group.len(), 1);
    assert_eq!(group[0].accounts.len(), 10000);
    assert_eq!(&group[0].document[..], &document);
    let older = AccountCatalogObservation {
        observed_at: observation.observed_at - std::time::Duration::from_secs(1),
        ..observation.clone()
    };
    assert!(!repo.save_account_catalog(&older, b"late").await.unwrap());
    sqlx::query("update provider_accounts set credential_revision=2 where id='acct_1'")
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(
        !repo
            .save_account_catalog(&observation, b"old revision")
            .await
            .unwrap()
    );
    sqlx::query("update provider_accounts set enabled=false where id='acct_2'")
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("delete from provider_accounts where id='acct_3'")
        .execute(&database.pool)
        .await
        .unwrap();
    let group = repo.load_account_catalogs(&provider).await.unwrap();
    assert_eq!(group[0].accounts.len(), 9997);
    assert!(
        group[0]
            .accounts
            .iter()
            .all(|a| !matches!(a.account_id.as_str(), "acct_1" | "acct_2" | "acct_3"))
    );
    // 刷新到期不改变目录排除结果；凭据变化与显式例外仍进入选号
    let hash: Vec<u8> = sqlx::query_scalar("select sha256($1::bytea)")
        .bind(&document)
        .fetch_one(&database.pool)
        .await
        .unwrap();
    let now = std::time::SystemTime::now();
    sqlx::query("update provider_account_model_catalogs set observed_at=now()-interval '1 hour' where account_id='acct_4'").execute(&database.pool).await.unwrap();
    let filter = gateway_core::account::AccountCatalogOmissions {
        documents: vec![hash.try_into().unwrap()],
        exceptions: vec![ProviderAccountId::new("acct_5").unwrap()],
        as_of: now,
    };
    let ids = (1..=10000)
        .map(|n| ProviderAccountId::new(format!("acct_{n}")).unwrap())
        .collect::<Vec<_>>();
    let candidates = repo
        .list_catalog_candidates(&provider, &ids, &filter)
        .await
        .unwrap();
    let ids = candidates
        .iter()
        .map(|a| a.id().as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids, std::collections::BTreeSet::from(["acct_1", "acct_5"]));
    // 相同正文的复查仍更新账号观测，正文变化后单独恢复，迟到写入不能撤回新目录
    let refreshed = AccountCatalogObservation {
        account_id: ProviderAccountId::new("acct_5").unwrap(),
        observed_at: SystemTime::now(),
        etag: Some("v2".into()),
        ..observation.clone()
    };
    assert!(
        repo.save_account_catalog(&refreshed, &document)
            .await
            .unwrap()
    );
    let restored = repo.load_account_catalogs(&provider).await.unwrap();
    assert_eq!(restored.len(), 1);
    let owner = restored[0]
        .accounts
        .iter()
        .find(|owner| owner.account_id == refreshed.account_id)
        .unwrap();
    assert_eq!(owner.etag, refreshed.etag);
    assert_eq!(
        chrono::DateTime::<Utc>::from(owner.observed_at).timestamp_micros(),
        chrono::DateTime::<Utc>::from(refreshed.observed_at).timestamp_micros()
    );
    assert_eq!(&restored[0].document[..], &document);
    let changed = AccountCatalogObservation {
        observed_at: SystemTime::now(),
        etag: Some("v3".into()),
        ..refreshed.clone()
    };
    assert!(
        repo.save_account_catalog(&changed, b"changed")
            .await
            .unwrap()
    );
    assert!(
        !repo
            .save_account_catalog(&refreshed, &document)
            .await
            .unwrap()
    );
    let restored = repo.load_account_catalogs(&provider).await.unwrap();
    assert_eq!(restored.len(), 2);
    let changed_group = restored
        .iter()
        .find(|group| &group.document[..] == b"changed")
        .unwrap();
    assert_eq!(changed_group.accounts.len(), 1);
    assert_eq!(changed_group.accounts[0].account_id, changed.account_id);
    database.close().await;
}

#[tokio::test]
async fn revoked_access_token_moves_exhausted_account_into_error_list_until_rotation() {
    let Some(database) = TestDatabase::create("revoked_access_token").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let id = ProviderAccountId::new("acct_quota_revoked").unwrap();
    let mut seed = account(id.as_str(), "quota-revoked-user");
    seed.access_token_expires_at = None;
    seed.has_refresh_token = true;
    repository.insert_provider_account(seed).await.unwrap();
    let before = repository.load_current_credential(&id).await.unwrap();
    let observed_at = SystemTime::now();
    repository
        .apply_quota_access(QuotaAccessChange {
            account_id: id.clone(),
            expected_revision: before.account.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, observed_at, None),
        })
        .await
        .unwrap();
    assert!(
        repository
            .expire_access_token(&before.account, observed_at)
            .await
            .unwrap()
    );
    let revoked = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(revoked.revision(), before.account.revision());
    assert!(revoked.quota().is_exhausted());
    assert!(revoked.access_token_expires_at().unwrap() <= SystemTime::now());
    let page = admin_account_store(&database.pool)
        .list_accounts(
            AccountListQuery {
                status: Some(AccountStatus::Error),
                page: 1,
                page_size: PageSize::new(10).unwrap(),
                provider_kind: None,
                group_filter: None,
                search: None,
                sort: Vec::new(),
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].account.id, id.as_str());
    let retry = CredentialCasUpdate::new(
        id.clone(),
        before.account.revision(),
        ProviderAccountUpdate {
            account_id: id.clone(),
            name: before.account.name().to_owned(),
            email: None,
            plan_type: None,
        },
        before.credential,
        true,
        before.account.access_token_expires_at(),
        Some(SystemTime::now() + Duration::from_secs(60)),
    )
    .unwrap()
    .preserving_profile()
    .preserving_access_token_expiry();
    assert!(matches!(
        repository.compare_and_swap_credential(retry).await.unwrap(),
        CredentialCasOutcome::Updated(_)
    ));
    let deferred = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(
        deferred.access_token_expires_at(),
        revoked.access_token_expires_at()
    );
    let rotation = credential_update(id.as_str(), deferred.revision().get(), "rotated-test-token");
    repository
        .compare_and_swap_credentials(rotation)
        .await
        .unwrap();
    assert!(
        !repository
            .expire_access_token(&before.account, SystemTime::now())
            .await
            .unwrap()
    );
    let current = repository.get_account(&id).await.unwrap().unwrap();
    assert!(current.access_token_expires_at().unwrap() > SystemTime::now());
    assert!(current.quota().is_exhausted());
    database.close().await;
}

#[tokio::test]
async fn cookie_cas_carries_confirmed_catalog_only_for_the_same_account_revision_and_plan() {
    use gateway_core::account::AccountCatalogObservation;
    let Some(db) = TestDatabase::create("cookie_catalog").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(db.pool.clone());
    let id = ProviderAccountId::new("acct_cookie").unwrap();
    repo.insert_provider_account(account(id.as_str(), "fixture"))
        .await
        .unwrap();
    let old = repo.load_current_credential(&id).await.unwrap();
    let obs = AccountCatalogObservation {
        account_id: id.clone(),
        revision: old.account.revision(),
        plan: old.account.plan_type().map(str::to_owned),
        etag: None,
        observed_at: SystemTime::now(),
    };
    assert!(repo.save_account_catalog(&obs, b"first").await.unwrap());
    let update = || repo.compare_and_swap_session_data(&old.account, old.credential.clone());
    let (a, b) = tokio::join!(update(), update());
    let mut revisions = [a.unwrap(), b.unwrap()].into_iter().flatten();
    let carried = revisions.next().unwrap();
    assert!(revisions.next().is_none());
    assert!(carried.same_plan);
    assert_eq!(carried.revision, old.account.revision().next().unwrap());
    let restored = repo
        .load_account_catalogs(old.account.provider())
        .await
        .unwrap();
    assert_eq!(restored[0].document.as_ref(), b"first");
    assert_eq!(restored[0].accounts[0].revision, carried.revision);
    assert!(!repo.save_account_catalog(&obs, b"late").await.unwrap());
    let confirmed = AccountCatalogObservation {
        revision: carried.revision,
        ..obs.clone()
    };
    assert!(
        repo.save_account_catalog(&confirmed, b"newer")
            .await
            .unwrap()
    );
    assert!(update().await.unwrap().is_none());
    assert_eq!(
        repo.load_account_catalogs(old.account.provider())
            .await
            .unwrap()[0]
            .document
            .as_ref(),
        b"newer"
    );
    let before_plan = repo.load_current_credential(&id).await.unwrap();
    repo.update_account(ProviderAccountUpdate {
        account_id: id.clone(),
        name: "fixture".into(),
        email: None,
        plan_type: Some("other".into()),
    })
    .await
    .unwrap();
    let changed = repo
        .compare_and_swap_session_data(&before_plan.account, before_plan.credential)
        .await
        .unwrap()
        .unwrap();
    assert!(!changed.same_plan);
    assert!(
        repo.load_account_catalogs(old.account.provider())
            .await
            .unwrap()
            .is_empty()
    );
    let new_plan = AccountCatalogObservation {
        revision: changed.revision,
        plan: Some("other".into()),
        ..obs
    };
    assert!(
        repo.save_account_catalog(&new_plan, b"new plan")
            .await
            .unwrap()
    );
    repo.compare_and_swap_credentials(credential_update(
        id.as_str(),
        changed.revision.get(),
        "new access",
    ))
    .await
    .unwrap();
    assert!(
        repo.load_account_catalogs(old.account.provider())
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}
