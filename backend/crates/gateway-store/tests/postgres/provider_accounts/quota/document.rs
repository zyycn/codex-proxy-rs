//! 额度文档的连接隔离与乐观写入测试

use super::*;

#[tokio::test]
async fn connection_changes_reject_in_flight_quota_writes() {
    for change in ["credential", "proxy", "disabled", "deleted"] {
        let Some(database) = TestDatabase::create("quota_connection").await else {
            return;
        };
        let repository = PgProviderAccountRepository::new(database.pool.clone());
        repository
            .insert_provider_account(account("acct_peer", "fixture"))
            .await
            .unwrap();
        let id = ProviderAccountId::new("acct_peer").unwrap();
        let current = repository.get_account(&id).await.unwrap().unwrap();
        let observation = QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: Some(UpstreamConnection::for_account(&current)),
            account_id: id.clone(),
            expected_revision: current.revision(),
            quota: OpaqueProviderData::new(json!({"value":"late"}).as_object().unwrap().clone()),
            observed_at: SystemTime::now(),
            plan_type: None,
            state: QuotaState::unknown(),
        };
        let sql = match change {
            "credential" => {
                "update provider_accounts set credential_revision = credential_revision + 1 where id = 'acct_peer'"
            }
            "proxy" => {
                "update provider_accounts set outbound_proxy_url = 'http://127.0.0.1:8080' where id = 'acct_peer'"
            }
            "disabled" => "update provider_accounts set enabled = false where id = 'acct_peer'",
            _ => "delete from provider_accounts where id = 'acct_peer'",
        };
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&database.pool)
            .await
            .unwrap();
        assert_eq!(
            repository
                .compare_and_swap_quota(observation)
                .await
                .unwrap(),
            QuotaWriteOutcome::Conflict,
            "{change}"
        );
        assert!(repository.get_quotas(&[id]).await.unwrap().is_empty());
        database.close().await;
    }
}

#[tokio::test]
async fn large_quota_uses_shared_snapshot_and_cannot_reappear_after_revocation() {
    let Some(database) = TestDatabase::create("large_quota").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_peer", "fixture"))
        .await
        .unwrap();
    let id = ProviderAccountId::new("acct_peer").unwrap();
    let current = repository.get_account(&id).await.unwrap().unwrap();
    let now = SystemTime::now();
    let observation = QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: Some(UpstreamConnection::for_account(&current)),
        account_id: id.clone(),
        expected_revision: current.revision(),
        quota: OpaqueProviderData::new(
            json!({"payload":"x".repeat(2 * 1024 * 1024)})
                .as_object()
                .unwrap()
                .clone(),
        ),
        observed_at: now,
        plan_type: None,
        state: QuotaState::unknown(),
    };
    assert_eq!(
        repository
            .compare_and_swap_quota(observation.clone())
            .await
            .unwrap(),
        QuotaWriteOutcome::Updated
    );
    assert!(repository.load_current_credential(&id).await.is_ok());
    let versions = repository
        .get_quota_versions(std::slice::from_ref(&id))
        .await
        .unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].credential_revision, current.revision());
    assert_eq!(
        repository
            .get_quotas(std::slice::from_ref(&id))
            .await
            .unwrap()[0]
            .quota,
        observation.quota
    );
    let mut cleared = observation.clone();
    cleared.quota = OpaqueProviderData::new(Default::default());
    cleared.observed_at = now + Duration::from_secs(1);
    repository.compare_and_swap_quota(cleared).await.unwrap();
    assert_eq!(
        repository
            .compare_and_swap_quota(observation)
            .await
            .unwrap(),
        QuotaWriteOutcome::Conflict
    );
    assert!(
        repository
            .get_quotas(std::slice::from_ref(&id))
            .await
            .unwrap()[0]
            .quota
            .expose_to_provider()
            .is_empty()
    );
    repository.set_enabled(&id, false).await.unwrap();
    repository.delete_account(&id).await.unwrap();
    assert!(
        repository
            .get_quota_versions(&[id])
            .await
            .unwrap()
            .is_empty()
    );
    database.close().await;
}

#[tokio::test]
async fn quota_merge_can_only_replace_the_snapshot_it_read() {
    use gateway_admin::model::accounts::PreparedQuotaPause;
    use gateway_core::account::{QuotaMergeBase, QuotaPauseDecision};
    let Some(database) = TestDatabase::create("quota_merge_base").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let id = ProviderAccountId::new("acct_merge").unwrap();
    repository
        .insert_provider_account(account(id.as_str(), "fixture"))
        .await
        .unwrap();
    let limits = json!({"codex:18000s": {"limitPercent": 95, "warmup": null}});
    sqlx::query("update provider_accounts set quota_settings = $2 where id = $1")
        .bind(id.as_str())
        .bind(&limits)
        .execute(&database.pool)
        .await
        .unwrap();
    let limits: gateway_core::account::AccountQuotaSettings =
        serde_json::from_value(limits).unwrap();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let later = start + Duration::from_secs(1);
    let observed = |base, observed_at, paused| QuotaObservation {
        merge_base: Some(QuotaMergeBase { observed_at: base }),
        quota_pause: Some(QuotaPauseDecision {
            limits: limits.clone(),
            expected_access_observed_at: None,
            paused,
        }),
        expected_connection: None,
        account_id: id.clone(),
        expected_revision: CredentialRevision::new(1).unwrap(),
        quota: OpaqueProviderData::new(Default::default()),
        observed_at,
        plan_type: None,
        state: QuotaState::unknown(),
    };
    let write = |base, at, paused| repository.compare_and_swap_quota(observed(base, at, paused));
    assert_eq!(
        write(None, start, true).await.unwrap(),
        QuotaWriteOutcome::Updated
    );
    for (base, at) in [
        (None, later),
        (Some(start - Duration::from_secs(1)), later),
        // PostgreSQL 时间精度为微秒，同一版本不能代表两份不同的快照
        (Some(start), start + Duration::from_nanos(1)),
    ] {
        assert_eq!(
            write(base, at, false).await.unwrap(),
            QuotaWriteOutcome::Conflict
        );
    }
    assert!(
        repository
            .get_account(&id)
            .await
            .unwrap()
            .unwrap()
            .quota_paused()
    );
    assert_eq!(
        write(Some(start), later, false).await.unwrap(),
        QuotaWriteOutcome::Updated
    );
    assert!(
        !repository
            .get_account(&id)
            .await
            .unwrap()
            .unwrap()
            .quota_paused()
    );
    // 快照时间不变，补入访问事实后，按旧基线合并的更新也必须重读
    let mut delayed = observed(Some(later), later, true);
    delayed.state = QuotaState::allowed(start);
    assert_eq!(
        repository.compare_and_swap_quota(delayed).await.unwrap(),
        QuotaWriteOutcome::Updated
    );
    assert_eq!(
        write(Some(later), later + Duration::from_secs(1), false)
            .await
            .unwrap(),
        QuotaWriteOutcome::Conflict
    );
    let current = repository.get_account(&id).await.unwrap().unwrap();
    assert!(current.quota_paused());
    assert_eq!(current.quota().observed_at(), Some(start));

    // 同一时间的展示快照不能让管理员按补写前的旧用量取消暂停
    let save = |access_observed_at, paused| {
        let pause = PreparedQuotaPause {
            settings: limits.clone(),
            previous_settings: limits.clone(),
            revision: gateway_admin::model::Revision::new(1).unwrap(),
            observed_at: Some(later.into()),
            access_observed_at,
            paused,
        };
        repository.batch_update_provider_accounts_admin(BatchUpdateProviderAccountsAdmin {
            account_ids: vec![id.as_str().into()],
            pauses: BTreeMap::from([(id.as_str().into(), pause)]),
            quota_settings: Some(limits.clone()),
            auto_use_quota_credits: None,
            outbound_proxy: None,
            platform_icon: None,
            name: None,
            notes: None,
            enabled: None,
            concurrency_limit: None,
            rpm_limit: None,
            weight: None,
            model_access: None,
            group_ids: None,
            audit: audit("audit_quota_settings", "update", id.as_str()),
        })
    };
    assert!(matches!(
        save(None, false).await,
        Err(StoreError::Conflict {
            kind: ConflictKind::StaleRevision,
            ..
        })
    ));
    save(Some(start.into()), true).await.unwrap();
    assert!(
        repository
            .get_account(&id)
            .await
            .unwrap()
            .unwrap()
            .quota_paused()
    );
    database.close().await;
}

#[tokio::test]
async fn snapshot_commit_preserves_newer_quota_failure() {
    let Some(database) = TestDatabase::create("quota_connection_evidence").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    repository
        .insert_provider_account(account("acct_peer", "fixture"))
        .await
        .unwrap();
    let id = ProviderAccountId::new("acct_peer").unwrap();
    let current = repository.get_account(&id).await.unwrap().unwrap();
    let now = SystemTime::now();
    let deadline = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
    repository
        .apply_quota_access(QuotaAccessChange {
            account_id: id.clone(),
            expected_revision: current.revision(),
            state: QuotaState::exhausted(
                QuotaEvidence::UsageLimitReached,
                now + Duration::from_secs(1),
                None,
            )
            .with_limit_window_minutes(Some(10080))
            .with_exhaustion_deadline(Some(deadline)),
        })
        .await
        .unwrap();
    let observation = QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: Some(UpstreamConnection::for_account(&current)),
        account_id: id.clone(),
        expected_revision: current.revision(),
        quota: OpaqueProviderData::new(json!({"observed":"valid"}).as_object().unwrap().clone()),
        observed_at: now,
        plan_type: None,
        state: QuotaState::allowed(now),
    };
    assert_eq!(
        repository
            .compare_and_swap_quota(observation)
            .await
            .unwrap(),
        QuotaWriteOutcome::Updated
    );
    let account = repository.get_account(&id).await.unwrap().unwrap();
    assert!(account.quota().is_exhausted());
    assert_eq!(account.quota().exhaustion_deadline(), Some(deadline));
    assert_eq!(account.quota().limit_window_minutes(), Some(10080));
    let persisted = repository
        .get_quotas(std::slice::from_ref(&id))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(persisted.state, account.quota());
    database.close().await;
}

#[tokio::test]
async fn managed_proxy_changes_clear_snapshots_and_reject_old_connections() {
    use crate::postgres::proxies::create_proxy;
    use gateway_admin::{
        model::{
            MutationActor, MutationContext,
            proxies::{NewProxy, ProxyDisabledPolicy, UpdateProxy},
        },
        ports::proxy::ProxyStore,
    };
    use gateway_store::postgres::PgProxyRepository;
    let Some(database) = TestDatabase::create("quota_managed_proxy").await else {
        return;
    };
    let repository = PgProviderAccountRepository::new(database.pool.clone());
    let proxies = PgProxyRepository::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "quota-proxy-test".to_owned(),
    };
    let mut proxy = create_proxy(
        &proxies,
        NewProxy {
            name: "fixture".to_owned(),
            proxy: gateway_core::account::OutboundProxy::parse("http://127.0.0.1:18080").unwrap(),
            auto_location: false,
            location: None,
            test: None,
        },
        &context,
    )
    .await
    .unwrap()
    .record;
    let mut input = account("acct_peer", "fixture");
    input.outbound_proxy = Some(proxy.proxy.clone());
    repository.insert_provider_account(input).await.unwrap();
    let id = ProviderAccountId::new("acct_peer").unwrap();
    assert_eq!(
        proxy.disabled_policy,
        ProxyDisabledPolicy::DeploymentDefault
    );
    for change in ["url", "disabled", "enabled", "policy"] {
        let current = repository.get_account(&id).await.unwrap().unwrap();
        let observation = QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: Some(UpstreamConnection::for_account(&current)),
            account_id: id.clone(),
            expected_revision: current.revision(),
            quota: OpaqueProviderData::new(
                json!({"value":"snapshot"}).as_object().unwrap().clone(),
            ),
            observed_at: SystemTime::now(),
            plan_type: None,
            state: QuotaState::unknown(),
        };
        assert_eq!(
            repository
                .compare_and_swap_quota(observation.clone())
                .await
                .unwrap(),
            QuotaWriteOutcome::Updated
        );
        let mut command = UpdateProxy {
            id: proxy.id.clone(),
            revision: proxy.revision,
            name: proxy.name.clone(),
            proxy: (change == "url").then(|| {
                gateway_core::account::OutboundProxy::parse("http://127.0.0.1:18081").unwrap()
            }),
            enabled: match change {
                "disabled" => Some(false),
                "enabled" => Some(true),
                _ => None,
            },
            disabled_policy: None,
            location: None,
            auto_location: None,
            max_websocket_connections: None,
            test: None,
        };
        if change == "policy" {
            // 暂停与恢复都保留原出口的额度，禁用期间单改策略才切换到部署默认出口
            for (enabled, disabled_policy) in [
                (false, Some(ProxyDisabledPolicy::PauseAccounts)),
                (true, None),
                (false, None),
            ] {
                let paused_or_resumed = proxies
                    .update(
                        UpdateProxy {
                            enabled: Some(enabled),
                            disabled_policy,
                            ..command.clone()
                        },
                        &context,
                    )
                    .await
                    .unwrap()
                    .record;
                assert_eq!(paused_or_resumed.enabled, enabled);
                assert_eq!(
                    paused_or_resumed.disabled_policy,
                    ProxyDisabledPolicy::PauseAccounts
                );
                assert_eq!(paused_or_resumed.account_count, 1);
                let cached = repository
                    .get_quotas(std::slice::from_ref(&id))
                    .await
                    .unwrap();
                assert_eq!(cached[0].quota, observation.quota);
                command.revision = paused_or_resumed.revision;
            }
            command.disabled_policy = Some(ProxyDisabledPolicy::DeploymentDefault);
        }
        proxy = proxies.update(command, &context).await.unwrap().record;
        assert_eq!(
            proxy.disabled_policy,
            ProxyDisabledPolicy::DeploymentDefault
        );
        assert!(
            repository
                .get_quotas(std::slice::from_ref(&id))
                .await
                .unwrap()
                .is_empty(),
            "{change}"
        );
        assert_eq!(
            repository
                .compare_and_swap_quota(observation)
                .await
                .unwrap(),
            QuotaWriteOutcome::Conflict,
            "{change}"
        );
        assert_eq!(
            repository
                .get_account(&id)
                .await
                .unwrap()
                .unwrap()
                .revision(),
            current.revision()
        );
    }
    // 模拟代理更新持有账号锁，额度查询已经开始但必须等待提交的交错
    let current = repository.get_account(&id).await.unwrap().unwrap();
    let observation = QuotaObservation {
        merge_base: None,
        quota_pause: None,
        expected_connection: Some(UpstreamConnection::for_account(&current)),
        account_id: id.clone(),
        expected_revision: current.revision(),
        quota: OpaqueProviderData::new(json!({"value":"late"}).as_object().unwrap().clone()),
        observed_at: SystemTime::now(),
        plan_type: None,
        state: QuotaState::unknown(),
    };
    let mut transaction = database.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("update outbound_proxies set enabled = true where id = $1")
        .bind(&proxy.id)
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query("update provider_accounts set updated_at = updated_at where id = $1")
        .bind(id.as_str())
        .execute(&mut *transaction)
        .await
        .unwrap();
    let pool = database.pool.clone();
    let writer = tokio::spawn(async move {
        PgProviderAccountRepository::new(pool)
            .compare_and_swap_quota(observation)
            .await
            .unwrap()
    });
    // 控制连接独立于已被更新事务和额度写入占用的数据连接池
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))").bind(blocker).fetch_one(&database.admin).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(writer.await.unwrap(), QuotaWriteOutcome::Conflict);
    assert!(repository.get_quotas(&[id]).await.unwrap().is_empty());
    database.close().await;
}

#[tokio::test]
async fn concurrent_quota_merges_require_the_current_document_even_without_pause_settings() {
    use gateway_core::account::QuotaMergeBase;
    let Some(db) = TestDatabase::create("quota_merge_concurrency").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(db.pool.clone());
    repo.insert_provider_account(account("acct_peer", "fixture"))
        .await
        .unwrap();
    let id = ProviderAccountId::new("acct_peer").unwrap();
    let current = repo.get_account(&id).await.unwrap().unwrap();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let observation = |base, at, value| QuotaObservation {
        merge_base: Some(QuotaMergeBase { observed_at: base }),
        quota_pause: None,
        expected_connection: Some(UpstreamConnection::for_account(&current)),
        account_id: id.clone(),
        expected_revision: current.revision(),
        observed_at: at,
        quota: OpaqueProviderData::new(json!({"groups":value}).as_object().unwrap().clone()),
        plan_type: None,
        state: QuotaState::allowed(at),
    };
    assert_eq!(
        repo.compare_and_swap_quota(observation(None, now, 0))
            .await
            .unwrap(),
        QuotaWriteOutcome::Updated
    );
    assert_eq!(
        repo.compare_and_swap_quota(observation(Some(now), now, 3))
            .await
            .unwrap(),
        QuotaWriteOutcome::Conflict
    );
    let later = now + Duration::from_micros(1);
    let (a, b) = tokio::join!(
        repo.compare_and_swap_quota(observation(Some(now), later, 1)),
        repo.compare_and_swap_quota(observation(Some(now), later, 2))
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (QuotaWriteOutcome::Updated, QuotaWriteOutcome::Conflict)
            | (QuotaWriteOutcome::Conflict, QuotaWriteOutcome::Updated)
    ));
    assert_eq!(
        repo.compare_and_swap_quota(observation(
            Some(later),
            later + Duration::from_micros(1),
            3
        ))
        .await
        .unwrap(),
        QuotaWriteOutcome::Updated
    );
    assert_eq!(
        repo.get_quotas(&[id]).await.unwrap()[0]
            .quota
            .expose_to_provider()["groups"],
        3
    );
    db.close().await;
}
