//! 验证管理账号查询的容量投影、分页筛选与授权提交

use super::*;

#[tokio::test]
async fn credential_export_checks_selected_scopes_and_audits_every_existing_account() {
    use gateway_admin::ports::store::AdminStoreErrorKind;

    let Some(db) = TestDatabase::create("account_export").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(db.pool.clone());
    let store = admin_account_store(&db.pool);
    let provider = ProviderKind::new("openai").unwrap();
    let ids = ["acct_b", "acct_a"].map(|id| ProviderAccountId::new(id).unwrap());
    for id in &ids {
        repository
            .insert_provider_account(account(id.as_str(), id.as_str()))
            .await
            .unwrap();
    }
    let scopes = store.builtin_account_identities(&ids).await.unwrap();
    let selected = ids.clone().map(|id| {
        let scope = &scopes[id.as_str()];
        assert_eq!(scope.provider_kind, provider);
        (id, scope.authentication_kind.clone())
    });
    let inputs = store
        .load_credentials_for_export(&provider, &selected)
        .await
        .unwrap();
    assert_eq!(
        inputs
            .iter()
            .map(|input| input.account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_b", "acct_a"]
    );

    let mut stale = selected.clone();
    stale[0].1 = "api_key".to_string();
    assert_eq!(
        store
            .load_credentials_for_export(&provider, &stale)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );
    assert_eq!(
        store
            .load_credentials_for_export(&ProviderKind::new("other").unwrap(), &selected)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );

    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "audit_batch_export".into(),
    };
    store
        .record_credential_export(&ids, &context)
        .await
        .unwrap();
    let rows: Vec<(String,i64)> = sqlx::query_as("select entity_ref, config_revision from admin_audit_events where admin_request_id=$1 and action='export_credentials' order by entity_ref")
        .bind(&context.request_id).fetch_all(&db.pool).await.unwrap();
    assert_eq!(rows, [("acct_a".into(), 1), ("acct_b".into(), 1)]);

    // Provider 准备好导出文档后账号被删，整批审计失败
    sqlx::query("delete from provider_accounts where id=$1")
        .bind(ids[0].as_str())
        .execute(&db.pool)
        .await
        .unwrap();
    let context = MutationContext {
        request_id: "audit_deleted_export".into(),
        ..context
    };
    assert_eq!(
        store
            .record_credential_export(&ids, &context)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );
    assert_eq!(audit_count(&db.pool, &context.request_id).await, 0);
    db.close().await;
}

#[tokio::test]
async fn quota_deadline_agrees_across_account_filters_summary_and_detail() {
    let Some(database) = TestDatabase::create("quota_deadline").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let store = admin_account_store(&database.pool);
    let now = SystemTime::now();
    let observed = now - Duration::from_secs(300);
    let id = "acct_quota_window";
    repository
        .insert_provider_account(account(id, id))
        .await
        .unwrap();
    for (deadline, status) in [
        (now + Duration::from_secs(60), AccountStatus::QuotaExhausted),
        (now, AccountStatus::Normal),
    ] {
        repository
            .apply_quota_access(QuotaAccessChange {
                account_id: ProviderAccountId::new(id).unwrap(),
                expected_revision: CredentialRevision::new(1).unwrap(),
                state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, observed, None)
                    .with_exhaustion_deadline(Some(deadline)),
            })
            .await
            .unwrap();
        let page = store
            .list_accounts(
                AccountListQuery {
                    page: 1,
                    page_size: PageSize::new(20).unwrap(),
                    provider_kind: None,
                    group_filter: None,
                    search: None,
                    status: Some(status),
                    sort: Vec::new(),
                },
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(
            page.summary.normal,
            u64::from(status == AccountStatus::Normal)
        );
        assert_eq!(
            page.summary.quota_exhausted,
            u64::from(status == AccountStatus::QuotaExhausted)
        );
        assert_eq!(page.items[0].projection.status, status);
        let detail = store
            .load_account(id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.projection.status, status);
        assert!(detail.account.quota.is_exhausted());
        assert!(detail.account.quota.reset_at().is_none());
    }
    database.close().await;
}

#[tokio::test]
async fn account_filters_details_and_dashboard_distinguish_model_limits_from_unavailability() {
    use super::super::{drain_analytics, observability::dashboard_repository_with_snapshot};
    use gateway_admin::model::observability::{AccountPoolMetrics, DashboardQuery};
    use gateway_core::account::AccountConcurrencyLimit;
    use gateway_core::provider_ports::{ProviderCooldownScope, ProviderScopedCooldown};

    let Some(database) = TestDatabase::create("account_model_cooldown").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let now = Utc::now();
    let until = SystemTime::from(now + TimeDelta::hours(1));
    let mut runtime = AccountRuntimeSnapshot::default();
    for id in [
        "acct_normal",
        "acct_stale",
        "acct_expired",
        "acct_model",
        "acct_group",
        "acct_whole",
        "acct_disabled",
    ] {
        let mut record = account(id, id);
        record.credential_observed_at = now;
        record.access_token_expires_at = Some(now + TimeDelta::hours(1));
        record.enabled = id != "acct_disabled";
        if id == "acct_model" {
            record.concurrency_limit = AccountConcurrencyLimit::new(3);
        }
        repository.insert_provider_account(record).await.unwrap();
    }
    // 组限流随额度快照写入，已过期的组和整号停用不归入限流中
    for (id, deadline) in [
        ("acct_group", until),
        ("acct_expired", now.into()),
        ("acct_disabled", until),
    ] {
        let observed_at = SystemTime::from(now - TimeDelta::minutes(1));
        let result = repository
            .compare_and_swap_quota(QuotaObservation {
                account_id: ProviderAccountId::new(id).unwrap(),
                expected_revision: CredentialRevision::new(1).unwrap(),
                expected_connection: None,
                merge_base: None,
                quota_pause: None,
                plan_type: None,
                quota: OpaqueProviderData::new(Default::default()),
                observed_at,
                state: QuotaState::allowed(observed_at).with_group_limited_until(Some(deadline)),
            })
            .await
            .unwrap();
        assert_eq!(result, QuotaWriteOutcome::Updated);
    }
    runtime.cooldown.insert("acct_whole".into(), until.into());
    for id in ["acct_model", "acct_stale", "acct_expired", "acct_disabled"] {
        runtime.model_cooldowns.insert(
            id.into(),
            vec![ProviderScopedCooldown::new(
                ProviderAccountId::new(id).unwrap(),
                CredentialRevision::new(1).unwrap(),
                ProviderCooldownScope::upstream_model(
                    gateway_core::routing::UpstreamModelId::new("gpt-5.4").unwrap(),
                ),
                if id == "acct_expired" {
                    now.into()
                } else {
                    until
                },
            )],
        );
    }
    sqlx::query("update provider_accounts set credential_revision = 2 where id = 'acct_stale'")
        .execute(&database.pool)
        .await
        .unwrap();

    let store = admin_account_store(&database.pool);
    drain_analytics(&database.pool).await;
    let dashboard = dashboard_repository_with_snapshot(&database.pool, runtime.clone());
    let expected = AccountPoolMetrics {
        total: 7,
        normal: 3,
        rate_limited: 3,
        disabled: 1,
        ..Default::default()
    };
    // 模型限流优先展示，叠加通用额度暂停时才扣除此账号的独立槽位
    for (paused, available, slots) in [(false, 5, 3), (true, 4, 0)] {
        sqlx::query(
            "update provider_accounts set quota_settings = $1, quota_paused = $2 where id = 'acct_model'",
        )
        .bind(json!({"codex:18000s": {"limitPercent": 95, "warmup": null}}))
        .bind(paused)
        .execute(&database.pool)
        .await
        .unwrap();
        let observation = dashboard
            .dashboard_summary(
                DashboardQuery::new(
                    TimeRange::new(now - TimeDelta::hours(1), now).unwrap(),
                    Default::default(),
                )
                .unwrap(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(observation.provider_accounts, expected);
        let capacity = observation.runtime_slots;
        assert_eq!(capacity.available_accounts, available);
        assert_eq!(capacity.inherited_accounts, 4);
        assert_eq!(capacity.overridden_slots, slots);

        for (status, ids) in [
            (
                AccountStatus::Normal,
                &["acct_expired", "acct_normal", "acct_stale"][..],
            ),
            (
                AccountStatus::RateLimited,
                &["acct_group", "acct_model", "acct_whole"],
            ),
            (AccountStatus::Disabled, &["acct_disabled"]),
        ] {
            let page = store
                .list_accounts(
                    AccountListQuery {
                        page: 1,
                        page_size: PageSize::new(20).unwrap(),
                        provider_kind: None,
                        group_filter: None,
                        search: None,
                        status: Some(status),
                        sort: Vec::new(),
                    },
                    gateway_admin::ports::store::AccountListContext {
                        runtime: runtime.clone(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(page.summary, expected);
            assert_eq!(page.total, ids.len() as u64);
            let mut actual: Vec<_> = page
                .items
                .iter()
                .map(|item| item.account.id.as_str())
                .collect();
            actual.sort_unstable();
            assert_eq!(actual, ids);
            for item in page.items {
                let id = item.account.id.as_str();
                assert_eq!(item.projection.status, status, "{id}");
                assert_eq!(item.projection.cooldown.is_some(), id == "acct_whole");
                assert_eq!(
                    item.model_cooldowns.len(),
                    usize::from(matches!(id, "acct_model" | "acct_disabled"))
                );
                let detail = store
                    .load_account(id, runtime.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(detail.projection, item.projection);
                assert_eq!(detail.model_cooldowns, item.model_cooldowns);
            }
        }
    }
    database.close().await;
}

#[tokio::test]
async fn import_name_only_overrides_a_single_account_and_keeps_batch_names() {
    use gateway_admin::model::accounts::AccountImportSettings;

    let Some(database) = TestDatabase::create("import_account_name").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for (index, (name, expected)) in [
        (Some("  自定义账号  "), vec!["自定义账号"]),
        (None, vec!["导入名称 0"]),
        (Some("  "), vec!["导入名称 0"]),
        (Some("批量不改名"), vec!["导入名称 0", "导入名称 1"]),
    ]
    .into_iter()
    .enumerate()
    {
        let records = (0..expected.len())
            .map(|item| {
                let id = format!("acct_name_{index}_{item}");
                let mut record = account(&id, &id);
                record.name = format!("导入名称 {item}");
                record
            })
            .collect::<Vec<_>>();
        let result = repository
            .import_provider_accounts(ImportProviderAccounts {
                outbound_proxy: None,
                settings: Some(AccountImportSettings {
                    platform_icon: None,
                    name: name.map(str::to_owned),
                    notes: None,
                    model_access: Default::default(),
                    enabled: true,
                    concurrency_limit: None,
                    rpm_limit: None,
                    weight: gateway_core::account::AccountWeight::DEFAULT,
                    group_ids: vec![],
                }),
                scope: ProviderAccountAdminScope {
                    provider_kind: "openai".to_owned(),
                },
                accounts: records,
                audit: audit(
                    &format!("audit_name_{index}"),
                    "import",
                    "provider_accounts",
                ),
            })
            .await
            .unwrap();
        for (id, name) in result.account_ids.iter().zip(expected) {
            assert_eq!(
                repository
                    .load_provider_account(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .summary
                    .name,
                name
            );
        }
    }
    database.close().await;
}

#[tokio::test]
async fn manual_proxy_location_keeps_the_last_detection_in_account_details() {
    use gateway_admin::model::proxies::DetectedProxyLocation;
    use gateway_core::account::{OutboundProxy, RequestLocation};

    let Some(database) = TestDatabase::create("account_manual_proxy_location").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let id = ProviderAccountId::new("acct_manual_location").unwrap();
    let mut fixture = account(id.as_str(), "manual-location");
    fixture.outbound_proxy = Some(OutboundProxy::parse("http://127.0.0.1:19090").unwrap());
    repository.insert_provider_account(fixture).await.unwrap();
    let detection = DetectedProxyLocation {
        location: RequestLocation::default(),
        exit_ipv4: Some("192.0.2.1".parse().unwrap()),
        exit_ipv6: None,
        detected_at: Utc::now(),
    };
    sqlx::query(
        "update outbound_proxies set auto_location=false,
             location_country='JP', location_region='Tokyo', location_city='Tokyo',
             location_timezone='Asia/Tokyo', detected_location_json=$2
         where id=(select outbound_proxy_id from provider_accounts where id=$1)",
    )
    .bind(id.as_str())
    .bind(sqlx::types::Json(&detection))
    .execute(&database.pool)
    .await
    .unwrap();

    let current = repository.get_account(&id).await.unwrap().unwrap();
    assert_eq!(current.request_location().unwrap().city, "Tokyo");
    let detail = admin_account_store(&database.pool)
        .load_account(id.as_str(), Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        detail.outbound_proxy_summary.unwrap().detected_location,
        Some(detection)
    );
    database.close().await;
}

#[tokio::test]
async fn proxy_pause_blocks_candidates_and_preserves_manual_account_switches() {
    use super::super::{observability_query_budget, proxies::context};
    use gateway_admin::{
        model::proxies::{ProxyDisabledPolicy, UpdateProxy},
        ports::{proxy::ProxyStore, store::AccountGroupStore},
    };
    use gateway_core::account::OutboundProxy;
    use gateway_store::postgres::{PgAccountGroupRepository, PgProxyRepository};

    let Some((database, bundle)) = TestDatabase::with_bundle("account_proxy_pause").await else {
        return;
    };
    let accounts = PgProviderAccountRepository::new(database.pool.clone());
    let admin = admin_account_store(&database.pool);
    let proxies = PgProxyRepository::new(database.pool.clone());
    let groups = PgAccountGroupRepository::new(database.pool.clone(), observability_query_budget());
    let provider = ProviderKind::new("openai").unwrap();
    let ids = ["acct_active", "acct_manual_off"].map(|id| ProviderAccountId::new(id).unwrap());
    let active = &ids[0];
    for id in &ids {
        let mut seed = account(id.as_str(), id.as_str());
        seed.enabled = id == active;
        seed.has_refresh_token = true;
        seed.outbound_proxy = Some(OutboundProxy::parse("http://127.0.0.1:18080").unwrap());
        accounts.insert_provider_account(seed).await.unwrap();
    }
    let group = AccountGroupId::new(format!("grp_{}", "1".repeat(32))).unwrap();
    sqlx::query(
        "with created as (
             insert into account_groups (id, name, color, enabled, created_at, updated_at)
             values ($1, 'Office', '#2563EBFF', true, now(), now()) returning id
         )
         insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         select g.id, a.id, now() from created g cross join provider_accounts a",
    )
    .bind(group.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    let initial = admin
        .load_account(active.as_str(), Default::default())
        .await
        .unwrap()
        .unwrap();
    let mut proxy = proxies
        .get(initial.account.outbound_proxy_id.as_deref().unwrap())
        .await
        .unwrap();
    let now = SystemTime::now();
    let refresh = ProviderRefreshQuery::new(
        provider.clone(),
        now + Duration::from_secs(7200),
        now,
        now,
        NonZeroU32::new(2).unwrap(),
    );
    let original = accounts.get_account(active).await.unwrap().unwrap();
    let observation = gateway_core::account::AccountCatalogObservation {
        account_id: active.clone(),
        revision: original.revision(),
        plan: original.plan_type().map(str::to_owned),
        etag: None,
        observed_at: now,
    };
    assert!(
        accounts
            .save_account_catalog(&observation, b"local")
            .await
            .unwrap()
    );
    // 选中一次后长期持有同一权限句柄。首次加载、策略更新与故障恢复共用发布流程。
    let policy = bundle.provider_ports().accounts().outbound_policy();
    assert!(!policy.allows(active));
    let control =
        gateway_core::prepare_control_plane(bundle.core_ports(), Default::default(), None)
            .activate()
            .await
            .unwrap();
    let scope = || control.snapshots().acquire().unwrap().all_account_scope();
    assert!(policy.allows(active));
    assert!(scope().allows(active));

    for (enabled, disabled) in [(false, 2), (true, 1)] {
        let updated = proxies
            .update(
                UpdateProxy {
                    id: proxy.id,
                    revision: proxy.revision,
                    name: proxy.name,
                    enabled: Some(enabled),
                    disabled_policy: (!enabled).then_some(ProxyDisabledPolicy::PauseAccounts),
                    proxy: None,
                    location: None,
                    auto_location: None,
                    max_websocket_connections: None,
                    test: None,
                },
                &context(),
            )
            .await
            .unwrap();
        proxy = updated.record;
        control
            .snapshot_control()
            .publish_committed(
                gateway_core::routing::ConfigRevision::new(updated.config_revision.get()).unwrap(),
            )
            .await;
        assert_eq!(scope().allows(active), enabled);
        for id in &ids {
            assert_eq!(policy.allows(id), enabled);
        }

        let page = admin
            .list_accounts(
                AccountListQuery {
                    page: 1,
                    page_size: PageSize::new(2).unwrap(),
                    provider_kind: None,
                    group_filter: None,
                    search: None,
                    status: Some(AccountStatus::Disabled),
                    sort: Vec::new(),
                },
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(page.summary.total, 2);
        assert_eq!(page.summary.normal, 2 - disabled);
        assert_eq!(page.summary.disabled, disabled);
        assert_eq!(page.total, disabled);
        assert_eq!(page.items.len() as u64, disabled);
        for item in page.items {
            assert_eq!(item.projection.status, AccountStatus::Disabled);
            assert_eq!(item.account.enabled, item.account.id == active.as_str());
            assert!(!item.account.effectively_enabled());
            assert_eq!(
                item.outbound_proxy_summary.unwrap().requests_blocked,
                !enabled
            );
        }
        let members = groups
            .load_account_group_members(std::slice::from_ref(&group))
            .await
            .unwrap();
        assert_eq!(members.len(), 2);
        for member in members {
            assert_eq!(
                member.status.enabled,
                enabled && member.account_id == active.as_str()
            );
        }

        for id in &ids {
            let current = accounts.get_account(id).await.unwrap().unwrap();
            assert_eq!(current.enabled(), id == active);
            assert_eq!(current.outbound_allowed(), enabled);
            assert_eq!(current.effectively_enabled(), enabled && current.enabled());
            assert_eq!(
                accounts.load_current_credential(id).await.unwrap().account,
                current
            );
        }
        let candidates = accounts
            .list_for_provider_accounts(&provider, &ids)
            .await
            .unwrap();
        let account = accounts.get_account(active).await.unwrap().unwrap();
        let (_, body) = accounts
            .load_local_catalog(&account)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&body[..], b"local");
        assert_eq!(
            accounts
                .load_account_catalogs(&provider)
                .await
                .unwrap()
                .len(),
            usize::from(enabled)
        );
        // 手动停用仅影响调度，只有代理暂停才阻止续期
        let background = accounts.list_for_provider(&provider, true).await.unwrap();
        let due = accounts
            .list_refresh_candidates(refresh.clone())
            .await
            .unwrap();
        if enabled {
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].id(), active);
            assert_eq!(background.len(), 2);
            assert_eq!(due.len(), 2);
        } else {
            assert!(candidates.is_empty());
            assert!(background.is_empty());
            assert!(due.is_empty());
        }
    }
    let revision = control.snapshots().acquire().unwrap().revision();
    sqlx::query("alter view egress_blocked_provider_accounts rename to missing_projection")
        .execute(&database.pool)
        .await
        .unwrap();
    control.snapshot_control().publish_committed(revision).await;
    assert!(control.snapshots().acquire().is_err());
    assert!(!policy.allows(active));
    sqlx::query("alter view missing_projection rename to egress_blocked_provider_accounts")
        .execute(&database.pool)
        .await
        .unwrap();
    control.snapshot_control().publish_committed(revision).await;
    assert!(policy.allows(active));
    drop(control);
    drop(bundle);
    database.close().await;
}

#[tokio::test]
async fn scoped_account_reads_follow_current_enabled_groups_without_losing_admin_details() {
    let Some(database) = TestDatabase::create("account_group_scope").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for id in ["acct_first", "acct_second", "acct_outside"] {
        repository
            .insert_provider_account(account(id, id))
            .await
            .unwrap();
    }
    let active = AccountGroupId::new(format!("grp_{}", "1".repeat(32))).unwrap();
    let disabled = AccountGroupId::new(format!("grp_{}", "2".repeat(32))).unwrap();
    sqlx::query(
        "insert into account_groups (id, name, color, enabled, created_at, updated_at)
         values ($1, 'Visible group', '#2563EBFF', true, now(), now()),
                ($2, 'Disabled group', '#2563EBFF', false, now(), now())",
    )
    .bind(active.as_str())
    .bind(disabled.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         values ($1, 'acct_first', now()), ($1, 'acct_outside', now()),
                ($2, 'acct_first', now()), ($2, 'acct_second', now())",
    )
    .bind(active.as_str())
    .bind(disabled.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    let store = admin_account_store(&database.pool);
    let ids = ["acct_first", "acct_second"].map(|id| ProviderAccountId::new(id).unwrap());
    assert!(
        store
            .load_accounts_in_enabled_groups(&ids, &[])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .load_accounts_in_enabled_groups(&ids, std::slice::from_ref(&disabled))
            .await
            .unwrap()
            .is_empty()
    );
    let accounts = store
        .load_accounts_in_enabled_groups(&ids, &[active.clone(), disabled])
        .await
        .unwrap();
    assert_eq!(
        accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_first"]
    );
    assert!(accounts[0].groups.is_empty());
    let detail = store
        .load_account("acct_first", AccountRuntimeSnapshot::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.account.groups.len(), 2);
    assert!(
        detail
            .account
            .groups
            .iter()
            .any(|group| group.id == active && group.name == "Visible group")
    );

    sqlx::query("update account_groups set enabled = false where id = $1")
        .bind(active.as_str())
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(
        store
            .load_accounts_in_enabled_groups(&ids, std::slice::from_ref(&active))
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("update account_groups set enabled = true where id = $1")
        .bind(active.as_str())
        .execute(&database.pool)
        .await
        .unwrap();
    sqlx::query("update account_group_accounts set provider_account_id = 'acct_second' where account_group_id = $1 and provider_account_id = 'acct_first'")
        .bind(active.as_str()).execute(&database.pool).await.unwrap();
    let accounts = store
        .load_accounts_in_enabled_groups(&ids, &[active])
        .await
        .unwrap();
    assert_eq!(
        accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_second"]
    );
    database.close().await;
}

#[tokio::test]
async fn credential_details_check_provider_and_keep_config_and_credential_revisions_separate() {
    let Some(database) = TestDatabase::create("account_credential_details").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let store = admin_account_store(&database.pool);
    let id = ProviderAccountId::new("acct_details").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    assert!(store.credential_details_by_id(&id).await.unwrap().is_none());
    repository
        .insert_provider_account(account(id.as_str(), "user-details"))
        .await
        .unwrap();
    let initial = store
        .credential_details(&provider, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        initial.config_revision.get(),
        current_revision(&database.pool).await as u64
    );
    assert!(
        store
            .credential_details(&ProviderKind::new("xai").unwrap(), &id)
            .await
            .unwrap()
            .is_none()
    );
    let revision = repository
        .compare_and_swap_credentials(credential_update(id.as_str(), 1, "rotated"))
        .await
        .unwrap();
    let current = store.credential_details_by_id(&id).await.unwrap().unwrap();
    assert_eq!(current.config_revision, initial.config_revision);
    assert_eq!(current.credential.credential_revision.get(), revision.get());
    assert_eq!(
        current.credential,
        store.load_account_record(&id).await.unwrap().unwrap()
    );
    database.close().await;
}

#[tokio::test]
async fn lightweight_account_reads_do_not_require_capacity_settings() {
    use gateway_admin::ports::store::AdminStoreErrorKind;

    let Some(database) = TestDatabase::create("account_existence").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_exists", "user-exists"))
        .await
        .unwrap();
    sqlx::query("delete from runtime_settings")
        .execute(&database.pool)
        .await
        .unwrap();
    let store = admin_account_store(&database.pool);
    let id = ProviderAccountId::new("acct_exists").unwrap();
    assert!(store.account_exists("acct_exists").await.unwrap());
    assert!(!store.account_exists("acct_missing").await.unwrap());
    assert_eq!(
        store.load_account_record(&id).await.unwrap().unwrap().id,
        "acct_exists"
    );
    assert_eq!(
        store
            .credential_details_by_id(&id)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );
    assert_eq!(
        store
            .load_account(id.as_str(), Default::default())
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::Unavailable
    );
    assert!(
        store
            .load_account_record(&ProviderAccountId::new("acct_missing").unwrap())
            .await
            .unwrap()
            .is_none()
    );
    database.close().await;
}

#[tokio::test]
async fn account_capacity_should_resolve_limits_for_list_and_detail() {
    let Some(database) = TestDatabase::create("account_capacity").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let store = admin_account_store(&database.pool);
    let mut limited = account("acct_override", "user-override");
    limited.concurrency_limit = gateway_core::account::AccountConcurrencyLimit::new(3);
    for record in [account("acct_inherited", "user-inherited"), limited] {
        repository.insert_provider_account(record).await.unwrap();
    }
    for default_limit in [10_i64, 0] {
        sqlx::query("update runtime_settings set max_concurrent_per_account = $1 where id = 1")
            .bind(default_limit)
            .execute(&database.pool)
            .await
            .unwrap();
        for counts in [
            None,
            Some(BTreeMap::from([("acct_override".to_owned(), 2)])),
        ] {
            let runtime = AccountRuntimeSnapshot {
                protection_rules: std::collections::BTreeMap::new(),
                in_flight: counts,
                ..Default::default()
            };
            let page = store
                .list_accounts(
                    AccountListQuery {
                        page: 1,
                        page_size: PageSize::new(20).unwrap(),
                        provider_kind: None,
                        group_filter: None,
                        search: None,
                        status: None,
                        sort: Vec::new(),
                    },
                    gateway_admin::ports::store::AccountListContext {
                        runtime: runtime.clone(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(page.items.len(), 2);
            for item in page.items {
                let inherited = item.account.id == "acct_inherited";
                let expected_limit = if inherited {
                    (default_limit > 0).then_some(10)
                } else {
                    Some(3)
                };
                assert_eq!(item.capacity.total_slots, expected_limit);
                assert_eq!(
                    item.capacity.used_slots,
                    runtime
                        .in_flight
                        .as_ref()
                        .map(|_| if inherited { 0 } else { 2 })
                );
                let detail = store
                    .load_account(&item.account.id, runtime.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(detail.capacity, item.capacity);
            }
        }
    }
    database.close().await;
}

#[tokio::test]
async fn account_search_matches_only_name_and_email_literal_substrings() {
    let Some(database) = TestDatabase::create("account_contains_search").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let mut record = account("acct_searchable", "upstream-user-needle");
    record.name = r"Team\Ops_100%".to_owned();
    record.email = Some("maker@example.invalid".to_owned());
    record.upstream_account_id = Some("upstream-account-marker".to_owned());
    repository.insert_provider_account(record).await.unwrap();
    let mut other = account("acct_other", "user-other");
    other.email = None;
    repository.insert_provider_account(other).await.unwrap();
    let store = admin_account_store(&database.pool);
    for (search, expected) in [
        ("ma", 1),
        ("ak", 1),
        ("EXAMPLE", 1),
        ("invalid", 1),
        (r"\OPS_", 1),
        ("_100%", 1),
        ("%", 1),
        (r"\", 1),
        ("searchable", 0),
        ("user-needle", 0),
        ("account-marker", 0),
        ("Ops_100_", 0),
        ("missing", 0),
    ] {
        let page = store
            .list_accounts(
                AccountListQuery {
                    page: 1,
                    page_size: PageSize::new(10).unwrap(),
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
        assert_eq!(page.total, expected, "search: {search}");
        assert_eq!(page.items.len() as u64, expected, "search: {search}");
        if expected == 1 {
            assert_eq!(page.items[0].account.id, "acct_searchable");
        }
    }
    database.close().await;
}

#[tokio::test]
async fn directory_applies_sort_rules_in_priority_order_before_paging() {
    use gateway_admin::ports::{
        provider::{AccountPlan, AccountPlanSort, ProviderAdminRegistry, QuotaPlanFields},
        store::AccountListContext,
    };

    struct Plans(ProviderAdminRegistry);
    impl AccountPlanSort for Plans {
        fn quota_fields(&self) -> BTreeMap<String, QuotaPlanFields> {
            BTreeMap::from([(
                "openai".to_owned(),
                QuotaPlanFields {
                    authentication: "oauth",
                    plan: &["plan_type"],
                    display: None,
                },
            )])
        }

        fn label(&self, plan: AccountPlan) -> String {
            self.0.label(plan)
        }
    }

    let Some(database) = TestDatabase::create("account_directory_order").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let store = admin_account_store(&database.pool);
    let plans = Plans(ProviderAdminRegistry::new([]).unwrap());
    let start = Utc::now() - TimeDelta::minutes(1);
    // ID 与入库时间顺序相反，最后两个账号模拟同一批导入
    for (id, seconds, auth, plan, observed) in [
        ("z", 1, "oauth", None, "free"),
        ("y", 2, "api_key", None, "free"),
        ("x", 3, "oauth", Some("free"), "plus"),
        ("b", 4, "oauth", Some("unknown"), "free"),
        ("a", 4, "oauth", Some("plus"), "free"),
    ] {
        let mut item = account(id, id);
        item.authentication_kind = auth.into();
        item.enabled = id != "z";
        item.plan_type = plan.map(str::to_owned);
        repository.insert_provider_account(item).await.unwrap();
        sqlx::query(
            "update provider_accounts
                set created_at = $2, provider_quota_json = jsonb_build_object('plan_type', $3::text),
                    quota_observed_at = updated_at
              where id = $1",
        )
        .bind(id)
        .bind(start + TimeDelta::seconds(seconds))
        .bind(observed)
        .execute(&database.pool)
        .await
        .unwrap();
    }
    // 代理名与 ID、地址顺序相反。停用代理仍按绑定名称排序，b 使用默认出口
    sqlx::raw_sql(
        "insert into outbound_proxies (id, name, proxy_url, enabled)
         values ('proxy_2', 'alpha', 'http://127.0.0.1:18002/', false),
                ('proxy_1', 'Beta', 'http://127.0.0.1:18001/', true);
         update provider_accounts set outbound_proxy_id =
           case when id = 'y' then 'proxy_1' else 'proxy_2' end where id <> 'b'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    // 分组 ID 与名称顺序相反，最早入库的 z 同时属于两个分组，b 未分组
    let alpha = format!("grp_{}", "2".repeat(32));
    let beta = format!("grp_{}", "1".repeat(32));
    sqlx::query(
        "insert into account_groups (id, name, color, enabled, created_at, updated_at)
         values ($1, 'alpha', '#2563EBFF', true, now(), now()),
                ($2, 'Beta', '#16A34AFF', false, now(), now())",
    )
    .bind(&alpha)
    .bind(&beta)
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         values ($1, 'z', now()), ($2, 'z', now()), ($1, 'y', now()),
                ($1, 'x', now()), ($2, 'a', now())",
    )
    .bind(&alpha)
    .bind(&beta)
    .execute(&database.pool)
    .await
    .unwrap();

    // 同套餐下 b 的用量高于先入库的 x，停用的 z 用量最高
    for (id, tokens) in [("x", 10), ("b", 50), ("z", 80)] {
        seed_model_request(
            &database.pool,
            ModelRequestSeed {
                request_id: id,
                account_id: id,
                provider_kind: "openai",
                model: "gpt-list",
                total_tokens: tokens,
                cost_amount: "0",
                started_at: start,
            },
        )
        .await
        .unwrap();
    }

    use AccountSortField::{Groups, LastUsedAt, Name, OutboundProxy, PlanType, Status, Usage};
    use SortDirection::{Asc, Desc};
    for (sort, expected) in [
        (vec![], ["z", "y", "x", "a", "b"]),
        (vec![(OutboundProxy, Asc)], ["b", "a", "x", "z", "y"]),
        (vec![(OutboundProxy, Desc)], ["y", "z", "x", "a", "b"]),
        (
            vec![(OutboundProxy, Asc), (Usage, Desc)],
            ["b", "z", "x", "a", "y"],
        ),
        (vec![(PlanType, Asc)], ["y", "z", "x", "b", "a"]),
        (vec![(PlanType, Desc)], ["a", "b", "x", "z", "y"]),
        (vec![(Groups, Asc)], ["b", "y", "x", "z", "a"]),
        (vec![(Groups, Desc)], ["a", "z", "x", "y", "b"]),
        (
            vec![(Status, Asc), (PlanType, Desc), (Usage, Desc)],
            ["a", "b", "x", "y", "z"],
        ),
        (
            vec![(PlanType, Desc), (Status, Asc), (Usage, Asc)],
            ["a", "x", "b", "z", "y"],
        ),
        (
            vec![
                (Groups, Asc),
                (PlanType, Desc),
                (Usage, Desc),
                (LastUsedAt, Asc),
            ],
            ["b", "x", "y", "z", "a"],
        ),
        (
            vec![(LastUsedAt, Desc), (Usage, Asc)],
            ["x", "b", "z", "a", "y"],
        ),
        (vec![(Status, Asc), (Name, Desc)], ["y", "x", "b", "a", "z"]),
    ] {
        let mut actual = Vec::new();
        for page in 1..=3 {
            let result = store
                .list_accounts(
                    AccountListQuery {
                        page,
                        page_size: PageSize::new(2).unwrap(),
                        provider_kind: None,
                        group_filter: None,
                        search: None,
                        status: None,
                        sort: sort
                            .iter()
                            .map(|&(field, direction)| AccountSort { field, direction })
                            .collect(),
                    },
                    AccountListContext {
                        plan_sort: Some(&plans),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(result.total, 5);
            actual.extend(result.items.into_iter().map(|item| item.account.id));
        }
        assert_eq!(actual, expected, "{sort:?}");
    }
    database.close().await;
}

#[tokio::test]
async fn provider_filter_applies_before_pagination_even_on_an_empty_page() {
    let Some(database) = TestDatabase::create("account_provider_filters").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for (index, provider) in ["openai", "xai", "xai"].into_iter().enumerate() {
        let mut record = account(
            &format!("acct_filter_{index}"),
            &format!("user-filter-{index}"),
        );
        record.provider_kind = provider.into();
        repository.insert_provider_account(record).await.unwrap();
    }
    let query = AccountListQuery {
        page: 2,
        page_size: PageSize::new(1).unwrap(),
        provider_kind: Some(ProviderKind::new("openai").unwrap()),
        group_filter: None,
        search: None,
        status: None,
        sort: Vec::new(),
    };
    let store = admin_account_store(&database.pool);
    let page = store
        .list_accounts(query.clone(), Default::default())
        .await
        .unwrap();
    assert!(page.items.is_empty());
    let literal = store
        .list_accounts(
            AccountListQuery {
                page: 1,
                provider_kind: Some(ProviderKind::new("all").unwrap()),
                ..query.clone()
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert!(literal.items.is_empty());
    assert_eq!(literal.total, 0);
    sqlx::query("delete from provider_accounts")
        .execute(&database.pool)
        .await
        .unwrap();
    let empty = store
        .list_accounts(query, Default::default())
        .await
        .unwrap();
    assert!(empty.items.is_empty());
    assert_eq!(empty.total, 0);
    database.close().await;
}

#[tokio::test]
async fn plugin_account_provider_filter_is_optional_and_applied_before_cursor_pagination() {
    let Some(database) = TestDatabase::create("plugin_account_scope").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    for id in ["acct_plugin_a", "acct_plugin_b", "acct_plugin_c"] {
        repository
            .insert_provider_account(account(id, &format!("user-{id}")))
            .await
            .unwrap();
    }
    let mut other_provider = account("acct_plugin_other", "user-other");
    other_provider.provider_kind = "xai".to_owned();
    repository
        .insert_provider_account(other_provider)
        .await
        .unwrap();
    let group_primary = AccountGroupId::new(format!("grp_{}", "a".repeat(32))).unwrap();
    let group_secondary = AccountGroupId::new(format!("grp_{}", "b".repeat(32))).unwrap();
    sqlx::query(
        "insert into account_groups (id, name, color, enabled, created_at, updated_at)
         values ($1, 'Primary plugin group', '#2563EBFF', true, now(), now()),
                ($2, 'Secondary plugin group', '#16A34AFF', false, now(), now())",
    )
    .bind(group_primary.as_str())
    .bind(group_secondary.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into account_group_accounts (account_group_id, provider_account_id, created_at)
         values ($1, 'acct_plugin_a', now()),
                ($2, 'acct_plugin_a', now()),
                ($2, 'acct_plugin_b', now())",
    )
    .bind(group_primary.as_str())
    .bind(group_secondary.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    let store = admin_account_store(&database.pool);
    let first = store
        .list_plugin_accounts(PluginAccountListQuery {
            provider_kind: Some(ProviderKind::new("openai").unwrap()),
            cursor: None,
            limit: PageSize::new(1).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(
        first
            .accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_plugin_a"]
    );
    assert_eq!(
        first.accounts[0]
            .groups
            .iter()
            .map(|group| (&group.id, group.name.as_str(), group.enabled))
            .collect::<Vec<_>>(),
        vec![
            (&group_primary, "Primary plugin group", true),
            (&group_secondary, "Secondary plugin group", false),
        ]
    );
    assert_eq!(
        first.next_cursor.as_ref().map(ProviderAccountId::as_str),
        Some("acct_plugin_a")
    );

    let second = store
        .list_plugin_accounts(PluginAccountListQuery {
            provider_kind: Some(ProviderKind::new("openai").unwrap()),
            cursor: first.next_cursor,
            limit: PageSize::new(1).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(
        second
            .accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        ["acct_plugin_b"]
    );
    assert_eq!(
        second.accounts[0]
            .groups
            .iter()
            .map(|group| &group.id)
            .collect::<Vec<_>>(),
        vec![&group_secondary]
    );
    assert_eq!(
        second.next_cursor.as_ref().map(ProviderAccountId::as_str),
        Some("acct_plugin_b")
    );

    // 未指定 Provider 时按全局账号 ID 跨 Provider 分页，Provider 归属与分组关联均来自持久记录
    let all = store
        .list_plugin_accounts(PluginAccountListQuery {
            provider_kind: None,
            cursor: None,
            limit: PageSize::new(16).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(
        all.accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>(),
        [
            "acct_plugin_a",
            "acct_plugin_b",
            "acct_plugin_c",
            "acct_plugin_other"
        ]
    );
    assert_eq!(
        all.accounts
            .iter()
            .map(|account| {
                account
                    .groups
                    .iter()
                    .map(|group| group.id.as_str())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
        vec![
            vec![group_primary.as_str(), group_secondary.as_str()],
            vec![group_secondary.as_str()],
            Vec::<&str>::new(),
            Vec::<&str>::new(),
        ]
    );
    assert!(all.next_cursor.is_none());

    database.close().await;
}

pub(super) fn credential(id: &str, user: &str) -> PreparedCredentialCreate {
    PreparedCredentialCreate {
        preserve_catalog_etag: None,
        account_id: ProviderAccountId::new(id).unwrap(),
        provider_kind: ProviderKind::new("openai").unwrap(),
        name: "login account".into(),
        email: None,
        upstream_user_id: Some(user.into()),
        upstream_account_id: None,
        plan_type: None,
        authentication_kind: "oauth".into(),
        provider_material: ProviderDocument::new(OpaqueProviderData::new(
            json!({"access_token":"test-only"})
                .as_object()
                .unwrap()
                .clone(),
        )),
        has_refresh_token: false,
        access_token_expires_at: None,
        next_refresh_at: None,
        enabled: true,
        credential_state: CredentialState::Ready,
        credential_observed_at: Utc::now(),
        outbound_proxy: None,
        model_access: None,
    }
}

pub(super) fn command(
    credential: PreparedCredentialCreate,
) -> (AuthorizationCommit, MutationContext) {
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "authorization-account".into(),
    };
    (
        AuthorizationCommit {
            key: gateway_admin::model::provider_credentials::AuthorizationReceiptKey::new(
                ProviderKind::new("openai").unwrap(),
                &uuid::Uuid::new_v4().to_string(),
                &context,
            )
            .unwrap(),
            settings: None,
            pending: PendingAuthorizationMutation::new(
                ProviderKind::new("openai").unwrap(),
                AuthorizationMutationTarget::Create {
                    name: "login".into(),
                },
                AuthorizationOwnerBinding::from_context(&context),
            ),
            credential: AuthorizationCredentialCommit::Create(Box::new(credential)),
        },
        context,
    )
}

#[tokio::test]
async fn authorization_returns_authoritative_account_id_and_revision() {
    let Some(database) = TestDatabase::create("authorization_account").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let (first, context) = command(credential("acct_existing", "user-one"));
    store.commit_authorization(first, &context).await.unwrap();
    let (authorization, context) = command(credential("acct_candidate", "user-one"));
    let result = store
        .commit_authorization(authorization, &context)
        .await
        .unwrap()
        .result;
    assert_eq!(result.account_id.as_str(), "acct_existing");
    assert_eq!(result.credential_revision.unwrap().get(), 2);
    assert_eq!(
        result.config_revision.get(),
        current_revision(&database.pool).await as u64
    );
    let accounts: i64 = sqlx::query_scalar("select count(*) from provider_accounts")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(accounts, 1);
    let audit: i64 =
        sqlx::query_scalar("select count(*) from admin_audit_events where action = 'authorize'")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(audit, 2, "两次授权各写入一次审计");
    database.close().await;
}

#[tokio::test]
async fn authorization_conflict_preserves_accounts_revision_and_audit() {
    let Some(database) = TestDatabase::create("authorization_conflict").await else {
        return;
    };
    let store = admin_account_store(&database.pool);
    let (seed, context) = command(credential("acct_existing", "user-one"));
    store.commit_authorization(seed, &context).await.unwrap();
    let before = current_revision(&database.pool).await;
    let (authorization, context) = command(credential("acct_existing", "different-user"));
    assert!(
        store
            .commit_authorization(authorization, &context)
            .await
            .is_err()
    );
    let accounts: Vec<String> = sqlx::query_scalar("select id from provider_accounts order by id")
        .fetch_all(&database.pool)
        .await
        .unwrap();
    assert_eq!(accounts, ["acct_existing"]);
    assert_eq!(current_revision(&database.pool).await, before);
    let audit: i64 =
        sqlx::query_scalar("select count(*) from admin_audit_events where action = 'authorize'")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(audit, 1);
    database.close().await;
}

#[tokio::test]
async fn reset_credit_guard_excludes_other_instances_and_releases_the_session_on_drop() {
    let Some(database) = TestDatabase::create("reset_credit_lock").await else {
        return;
    };
    let gateway = admin_account_store(&database.pool);
    let worker = admin_account_store(&database.pool);
    let mut first = gateway
        .try_lock_reset_credit("acct_a")
        .await
        .unwrap()
        .unwrap();
    assert!(
        worker
            .try_lock_reset_credit("acct_a")
            .await
            .unwrap()
            .is_none()
    );
    let second = worker
        .try_lock_reset_credit("acct_b")
        .await
        .unwrap()
        .unwrap();
    first.check().await.unwrap();
    // 两个锁会话不能占用测试业务池仅有的两个名额
    let pooled = tokio::time::timeout(Duration::from_secs(2), database.pool.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(pooled);
    drop(first);
    // 专用连接归还时异步清锁，等待同一账号实际可用
    let mut next = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(guard) = worker.try_lock_reset_credit("acct_a").await.unwrap() {
                break guard;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    next.check().await.unwrap();
    drop((next, second));
    database.close().await;
}

#[tokio::test]
async fn reset_credit_session_is_bounded_cleared_before_reuse_and_replaced_after_disconnect() {
    use gateway_admin::ports::store::AdminStoreErrorKind;

    let Some(database) = TestDatabase::create("reset_credit_session").await else {
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let store = admin_account_store(&pool);
    let owner = |account: &'static str| {
        sqlx::query_scalar::<_, i32>(
            "select pid from pg_locks
             where locktype='advisory' and granted and objsubid=1
               and database=(select oid from pg_database where datname=current_database())
               and classid::bigint=((hashtextextended(current_schema() || ':' || $1::text,739223)>>32)&4294967295)
               and objid::bigint=(hashtextextended(current_schema() || ':' || $1::text,739223)&4294967295)",
        )
        .bind(account)
        .fetch_optional(&database.pool)
    };
    let first = store.try_lock_reset_credit("a").await.unwrap().unwrap();
    let pid = owner("a").await.unwrap().unwrap();
    assert!(matches!(store.try_lock_reset_credit("b").await,
        Err(error) if error.kind() == AdminStoreErrorKind::Unavailable));
    drop(first);
    let mut second = store.try_lock_reset_credit("b").await.unwrap().unwrap();
    assert_eq!(owner("b").await.unwrap(), Some(pid));
    assert_eq!(owner("a").await.unwrap(), None);

    // 只终止本测试独立 schema 中已经持锁的会话
    let terminated: bool = sqlx::query_scalar("select pg_terminate_backend($1, 2000)")
        .bind(pid)
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert!(terminated);
    assert_eq!(
        second.check().await.unwrap_err().kind(),
        AdminStoreErrorKind::Unavailable
    );
    drop(second);
    let mut recovered = store.try_lock_reset_credit("b").await.unwrap().unwrap();
    recovered.check().await.unwrap();
    assert_ne!(owner("b").await.unwrap().unwrap(), pid);
    drop(recovered);
    pool.close().await;
    database.close().await;
}

#[tokio::test]
async fn reset_credit_automation_persists_pending_checks_cas_and_follows_account_lifecycle() {
    use gateway_admin::{
        model::reset_credit_automation::*,
        ports::reset_credit_automation::ResetCreditAutomationStore as _,
    };
    let Some(database) = TestDatabase::create("reset_credit_automation").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_automation", "user-automation"))
        .await
        .unwrap();
    let store = admin_account_store(&database.pool);
    let now: chrono::DateTime<Utc> = sqlx::query_scalar("select now()")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    let mut record = ResetCreditAutomation {
        account_id: "acct_automation".into(),
        enabled: true,
        revision: 0,
        next_run_at: now + TimeDelta::hours(2),
        state: ResetCreditAutomationState {
            next_weekly_check_at: None,
            awaiting_weekly_recovery_since: None,
            next_discovery_at: now + TimeDelta::days(1),
            credits: vec![],
            pending: Some(PendingResetCredit {
                credit: PlannedResetCredit {
                    id: "card_1".into(),
                    expires_at: now + TimeDelta::minutes(5),
                },
                redeem_request_id: uuid::Uuid::new_v4().to_string(),
            }),
            retry_at: Some(now + TimeDelta::seconds(30)),
            failures: 1,
            last_result: Some("pending".into()),
        },
    };
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "automation-test".into(),
    };
    record.revision = store
        .save_reset_credit_automation(&record, Some(&context))
        .await
        .unwrap();
    let loaded = store
        .reset_credit_automation(&record.account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.state, record.state);
    use gateway_store::postgres::{PgRuntimeSettingsRepository, RuntimeSettingsRepository as _};
    let settings = PgRuntimeSettingsRepository::new(database.pool.clone());
    assert_eq!(
        settings
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .reset_credit_lead_minutes,
        10
    );
    let mut update = super::super::runtime_settings::settings_with_margin(3600);
    settings
        .update_runtime_settings(update.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .reset_credit_automation(&record.account_id)
            .await
            .unwrap()
            .unwrap(),
        loaded,
        "unrelated settings must not replan"
    );
    update.values.reset_credit_lead_minutes = 20;
    settings.update_runtime_settings(update).await.unwrap();
    // 重规划使用数据库时钟，立即到期的断言与后续查询保持相同时间源
    let replanned_at: chrono::DateTime<Utc> = sqlx::query_scalar("select now()")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    let replanned = store
        .reset_credit_automation(&record.account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        replanned.state, record.state,
        "replan preserves pending idempotency key"
    );
    assert!(replanned.revision > record.revision);
    assert!(replanned.next_run_at <= replanned_at);
    record = replanned;

    assert_eq!(
        store
            .due_reset_credit_automations(replanned_at, 1)
            .await
            .unwrap(),
        [record.account_id.clone()]
    );
    repository
        .update_provider_account(profile(&record.account_id, "updated profile"))
        .await
        .unwrap();
    repository
        .set_provider_account_enabled(&record.account_id, false)
        .await
        .unwrap();
    assert_eq!(
        store
            .reset_credit_automation(&record.account_id)
            .await
            .unwrap()
            .unwrap(),
        record,
        "account edits preserve the automation plan"
    );
    assert!(
        store
            .due_reset_credit_automations(replanned_at, 10)
            .await
            .unwrap()
            .is_empty()
    );
    repository
        .set_provider_account_enabled(&record.account_id, true)
        .await
        .unwrap();
    let stale = record.clone();
    record.enabled = false;
    record.revision = store
        .save_reset_credit_automation(&record, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .save_reset_credit_automation(&stale, None)
            .await
            .unwrap_err()
            .kind(),
        gateway_admin::ports::store::AdminStoreErrorKind::Conflict
    );
    assert!(
        store
            .due_reset_credit_automations(replanned_at, 10)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("delete from provider_accounts where id = $1")
        .bind(&record.account_id)
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(
        store
            .reset_credit_automation(&record.account_id)
            .await
            .unwrap()
            .is_none()
    );
    database.close().await;
}

#[tokio::test]
async fn platform_icon_is_owned_by_account_and_survives_credential_changes() {
    use gateway_admin::model::accounts::AccountImportSettings;

    let Some(database) = TestDatabase::create("account_icon").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let api_account = |id: &str, identity: &str| {
        let mut record = account(id, identity);
        record.authentication_kind = "api_key".to_owned();
        record.provider_credentials_json = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::json!({
                "base_url": "https://example.invalid/v1",
                "api_key": "test-key"
            }),
            256 * 1024,
        )
        .unwrap();
        record
    };
    for id in ["acct_first", "acct_second"] {
        repository
            .insert_provider_account(api_account(id, id))
            .await
            .unwrap();
    }
    let store = admin_account_store(&database.pool);
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "account-icon".to_owned(),
    };
    let mut edit = UpdateAccount {
        account_id: "acct_first".to_owned(),
        platform_icon: Some("DeepSeek".to_owned()),
        name: None,
        notes: None,
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        model_access: None,
        group_ids: vec![],
        outbound_proxy: None,
    };
    let icon_for = async |id: &str| {
        store
            .load_account(id, AccountRuntimeSnapshot::default())
            .await
            .unwrap()
            .unwrap()
            .platform_icon
    };
    store.update_account(edit.clone(), &context).await.unwrap();
    assert_eq!(icon_for("acct_first").await.as_deref(), Some("DeepSeek"));
    assert!(icon_for("acct_second").await.is_none());
    edit.account_id = "acct_second".to_owned();
    edit.platform_icon = Some("Claude".to_owned());
    store.update_account(edit.clone(), &context).await.unwrap();
    assert_eq!(icon_for("acct_first").await.as_deref(), Some("DeepSeek"));

    // 省略整份设置或仅省略图标，都保留已有账号的选择；新账号不继承同地址图标
    for (index, settings) in [
        None,
        Some(AccountImportSettings {
            platform_icon: None,
            name: None,
            notes: None,
            enabled: true,
            concurrency_limit: None,
            rpm_limit: None,
            weight: gateway_core::account::AccountWeight::DEFAULT,
            model_access: None,
            group_ids: vec![],
        }),
    ]
    .into_iter()
    .enumerate()
    {
        repository
            .import_provider_accounts(ImportProviderAccounts {
                outbound_proxy: None,
                settings,
                scope: ProviderAccountAdminScope {
                    provider_kind: "openai".to_owned(),
                },
                accounts: vec![
                    api_account("acct_candidate", "acct_first"),
                    api_account("acct_new", "acct_new"),
                ],
                audit: audit(
                    &format!("audit_icon_import_{index}"),
                    "import",
                    "provider_accounts",
                ),
            })
            .await
            .unwrap();
        assert_eq!(icon_for("acct_first").await.as_deref(), Some("DeepSeek"));
        assert!(icon_for("acct_new").await.is_none());
    }
    let mut credential = credential_update("acct_first", 3, "rotated");
    credential.provider_credentials_json = JsonObject::try_from_value(
        "provider_credentials_json",
        serde_json::json!({
            "base_url": "https://other.example.invalid/v2",
            "api_key": "rotated-key"
        }),
        256 * 1024,
    )
    .unwrap();
    repository
        .rotate_provider_account(RotateProviderAccount {
            settings: None,
            scope: ProviderAccountAdminScope {
                provider_kind: "openai".to_owned(),
            },
            profile: profile("acct_first", "first"),
            replacement_identity: None,
            credential,
            audit: audit("audit_icon_rotate", "rotate", "acct_first"),
        })
        .await
        .unwrap();
    assert_eq!(icon_for("acct_first").await.as_deref(), Some("DeepSeek"));

    edit.account_id = "acct_first".to_owned();
    edit.platform_icon = Some("Gemini".to_owned());
    let before = repository
        .load_provider_account("acct_first")
        .await
        .unwrap();
    // 审计失败发生在图标写入之后，凭据和图标必须一起回滚
    assert!(
        repository
            .rotate_provider_account(RotateProviderAccount {
                settings: Some(edit.clone()),
                scope: ProviderAccountAdminScope {
                    provider_kind: "openai".to_owned()
                },
                profile: profile("acct_first", "failed"),
                replacement_identity: None,
                credential: credential_update("acct_first", 4, "failed"),
                audit: audit("audit_icon_rotate", "rotate", "acct_first"),
            })
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .load_provider_account("acct_first")
            .await
            .unwrap(),
        before
    );
    assert_eq!(icon_for("acct_first").await.as_deref(), Some("DeepSeek"));

    edit.platform_icon = Some(String::new());
    store.update_account(edit, &context).await.unwrap();
    assert!(icon_for("acct_first").await.is_none());
    assert_eq!(icon_for("acct_second").await.as_deref(), Some("Claude"));
    database.close().await;
}
