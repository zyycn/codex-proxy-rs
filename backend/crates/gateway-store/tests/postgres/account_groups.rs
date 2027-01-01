//! 验证账号分组聚合、Key 绑定与分组策略的持久化

use std::{collections::BTreeMap, time::Duration};

use gateway_admin::{
    model::{
        BatchResult, MutationActor, MutationContext, PageSize,
        account_groups::{
            AccountGroupColor, AccountGroupListQuery, DeleteAccountGroup, NewAccountGroup,
        },
        client_keys::NewClientKey,
        client_keys::UpdateClientKey,
    },
    ports::store::{AccountGroupStore, AdminStoreErrorKind, CLIENT_KEY_REFERENCE, ClientKeyStore},
};
use gateway_core::{
    account::{FastMode, GroupPermissions},
    policy::{ClientApiKeyId, RateLimits},
    routing::AccountGroupId,
};
use gateway_store::postgres::{
    ObservabilityQueryBudget, PgAccountGroupRepository, PgAdminClientKeyStore,
    PgRuntimeSnapshotRepository, RuntimeSnapshotRepository,
};

use super::TestDatabase;

const MIXED_GROUP: &str = "grp_00000000000000000000000000000001";
const EMPTY_GROUP: &str = "grp_00000000000000000000000000000002";

#[tokio::test]
async fn groups_aggregate_cross_provider_members_and_key_bindings_without_multiplication() {
    let Some(database) = TestDatabase::create("account_group_aggregate").await else {
        return;
    };
    // 显式固定继承上限，让分组聚合断言不依赖安装时的初始设置
    sqlx::query("update runtime_settings set max_concurrent_per_account = 3 where id = 1")
        .execute(&database.pool)
        .await
        .expect("set inherited account concurrency");
    seed_account(
        &database.pool,
        "acct_group_openai",
        "openai",
        "OpenAI Account",
    )
    .await;
    seed_account(&database.pool, "acct_group_xai", "xai", "xAI Account").await;
    sqlx::query(
        "update provider_accounts set concurrency_limit = 4 where id = 'acct_group_openai'",
    )
    .execute(&database.pool)
    .await
    .expect("set account concurrency override");

    let groups = PgAccountGroupRepository::new(
        database.pool.clone(),
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap(),
    );
    let keys = PgAdminClientKeyStore::new(database.pool.clone());
    let mixed_group = group_id(MIXED_GROUP);
    let empty_group = group_id(EMPTY_GROUP);
    groups
        .create_account_group(
            NewAccountGroup {
                permissions: Default::default(),
                model_access: Default::default(),
                fast_mode: FastMode::Default,
                id: mixed_group.clone(),
                name: "Mixed Production".to_owned(),
                description: Some("cross-provider".to_owned()),
                color: group_color("#2563EBFF"),
            },
            &context("create-mixed"),
        )
        .await
        .expect("create mixed account group");
    groups
        .create_account_group(
            NewAccountGroup {
                permissions: Default::default(),
                model_access: Default::default(),
                fast_mode: FastMode::Default,
                id: empty_group.clone(),
                name: "Empty Pool".to_owned(),
                description: None,
                color: group_color("#06B6D4CC"),
            },
            &context("create-empty"),
        )
        .await
        .expect("create empty account group");
    assign_accounts(
        &database.pool,
        MIXED_GROUP,
        &["acct_group_openai", "acct_group_xai"],
    )
    .await;

    for (id, group_ids) in [
        ("key_group_one", vec![mixed_group.clone()]),
        ("key_group_two", vec![mixed_group.clone()]),
        ("key_empty_pool", vec![empty_group.clone()]),
        ("key_all_accounts", Vec::new()),
    ] {
        keys.create_client_key(new_key(id, group_ids), &context(id))
            .await
            .expect("create scoped client key");
    }
    // 多分组 Key 的请求费用只计入实际承接账号所属的分组，Key 绑定的其他分组不重复计费
    seed_group_cost_snapshot(
        &database.pool,
        "req_dual_group_key",
        "acct_group_openai",
        &[MIXED_GROUP, EMPTY_GROUP],
        "1.5",
    )
    .await;
    // 归属跟随完成请求的账号，而不是 Client Key 绑定的分组快照
    seed_group_cost_snapshot(
        &database.pool,
        "req_account_attribution",
        "acct_group_xai",
        &[EMPTY_GROUP],
        "2.25",
    )
    .await;

    let page = groups
        .list_account_groups(AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(20).expect("page size"),
            search: None,
            enabled: None,
        })
        .await
        .expect("list account groups");
    let members = groups
        .load_account_group_members(std::slice::from_ref(&mixed_group))
        .await
        .expect("load current-page group members");
    assert_eq!(members.len(), 2);
    assert_eq!(
        members
            .iter()
            .map(|member| member.total_slots)
            .sum::<Option<u64>>(),
        Some(7)
    );
    assert_eq!(page.total, 2);
    let by_id = page
        .items
        .into_iter()
        .map(|group| (group.id.to_string(), group))
        .collect::<BTreeMap<_, _>>();
    let mixed = by_id.get(MIXED_GROUP).expect("mixed group");
    assert_eq!(mixed.member_count, 2);
    assert_eq!(
        mixed.provider_counts,
        BTreeMap::from([("openai".to_owned(), 1), ("xai".to_owned(), 1)])
    );
    assert_eq!(mixed.client_key_count, 2);
    // PostgreSQL 返回持久页与 member facts；实时状态/容量由 Admin query service 投影
    assert_eq!(mixed.account_summary.available, 0);
    assert_eq!(mixed.account_summary.limited, 0);
    assert_eq!(mixed.account_summary.total, 0);
    assert_eq!(mixed.capacity.used_slots, None);
    assert_eq!(mixed.capacity.total_slots, Some(0));
    assert_eq!(mixed.usage.today_usd.as_str(), "3.75");
    assert_eq!(mixed.usage.retained_total_usd.as_str(), "3.75");
    let empty = by_id.get(EMPTY_GROUP).expect("empty group");
    assert_eq!(empty.member_count, 0);
    assert!(empty.provider_counts.is_empty());
    assert_eq!(empty.client_key_count, 1);
    assert_eq!(empty.usage.today_usd.as_str(), "0");
    assert_eq!(empty.usage.retained_total_usd.as_str(), "0");

    let all_key = keys
        .reveal_client_key(&client_key_id("key_all_accounts"))
        .await
        .expect("reveal all-accounts key")
        .expect("all-accounts key exists");
    assert!(all_key.record.groups.is_empty());
    assert_eq!(
        all_key
            .record
            .provider_kinds
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>(),
        ["openai", "xai"]
    );
    let empty_pool_key = keys
        .reveal_client_key(&client_key_id("key_empty_pool"))
        .await
        .expect("reveal empty-pool key")
        .expect("empty-pool key exists");
    assert_eq!(empty_pool_key.record.groups.len(), 1);
    assert!(empty_pool_key.record.provider_kinds.is_empty());

    let (scope_revision, widened) = keys
        .update_client_key(
            UpdateClientKey {
                validity: Default::default(),
                peer_sharing: None,
                request_profile_override_updates: Default::default(),
                daily_limit_usd: None,
                weekly_limit_usd: None,
                id: client_key_id("key_group_one"),
                name: "key_group_one".to_owned(),
                label: None,
                group_ids: Vec::new(),
                limits: RateLimits::unlimited(),
            },
            &context("widen-group-key"),
        )
        .await
        .expect("widen restricted key to all accounts");
    assert!(widened.groups.is_empty());
    let scope_audit: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events
         where admin_request_id = 'widen-group-key'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load scope widening audit");
    assert!(scope_audit.contains(&"routing_scope:groups->all".to_owned()));
    assert_eq!(current_revision(&database.pool).await, scope_revision.get());
    let (restricted_revision, restricted) = keys
        .update_client_key(
            UpdateClientKey {
                validity: Default::default(),
                peer_sharing: None,
                request_profile_override_updates: Default::default(),
                daily_limit_usd: None,
                weekly_limit_usd: None,
                id: client_key_id("key_group_one"),
                name: "key_group_one".to_owned(),
                label: None,
                group_ids: vec![empty_group],
                limits: RateLimits::unlimited(),
            },
            &context("restrict-all-key"),
        )
        .await
        .expect("restrict all-accounts key to groups");
    assert_eq!(restricted.groups.len(), 1);
    let restricted_audit: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events
         where admin_request_id = 'restrict-all-key'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load scope restriction audit");
    assert!(restricted_audit.contains(&"routing_scope:all->groups".to_owned()));
    assert_eq!(
        current_revision(&database.pool).await,
        restricted_revision.get()
    );

    let revision_before_delete = current_revision(&database.pool).await;
    let audit_before_delete = audit_count(&database.pool).await;
    let results = groups
        .delete_account_groups(
            vec![DeleteAccountGroup { id: mixed_group }],
            &context("delete-referenced"),
        )
        .await
        .unwrap();
    let [BatchResult::Completed(Err(error))] = results.as_slice() else {
        panic!("referenced group must not be deleted");
    };
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(error.resource(), CLIENT_KEY_REFERENCE);
    assert_eq!(
        current_revision(&database.pool).await,
        revision_before_delete
    );
    assert_eq!(audit_count(&database.pool).await, audit_before_delete);

    database.close().await;
}

#[tokio::test]
async fn group_deletion_preserves_input_order_and_commits_successes_with_their_audits_once() {
    let Some(database) = TestDatabase::create("account_group_delete").await else {
        return;
    };
    const OTHER: &str = "grp_00000000000000000000000000000003";
    const MISSING: &str = "grp_00000000000000000000000000000004";
    let groups =
        PgAccountGroupRepository::new(database.pool.clone(), super::observability_query_budget());
    for id in [MIXED_GROUP, EMPTY_GROUP, OTHER] {
        groups
            .create_account_group(
                NewAccountGroup {
                    id: group_id(id),
                    name: id.to_owned(),
                    description: None,
                    color: group_color("#2563EBFF"),
                    permissions: Default::default(),
                    model_access: Default::default(),
                    fast_mode: FastMode::Default,
                },
                &context("create-delete-group"),
            )
            .await
            .unwrap();
    }
    PgAdminClientKeyStore::new(database.pool.clone())
        .create_client_key(
            new_key("key_group_delete", vec![group_id(MIXED_GROUP)]),
            &context("reference-group"),
        )
        .await
        .unwrap();
    let commands = [OTHER, MIXED_GROUP, MISSING, EMPTY_GROUP]
        .map(|id| DeleteAccountGroup { id: group_id(id) })
        .to_vec();
    let before = current_revision(&database.pool).await;
    let audits_before = audit_count(&database.pool).await;

    // 审计失败时整批回滚，下一次请求仍应能删除两个未被引用的分组
    sqlx::query(
        "alter table admin_audit_events add constraint reject_group_audit
                 check (admin_request_id <> 'reject-group-delete')",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    groups
        .delete_account_groups(commands.clone(), &context("reject-group-delete"))
        .await
        .expect_err("failed audit must roll back the batch");
    assert_eq!(current_revision(&database.pool).await, before);
    assert_eq!(audit_count(&database.pool).await, audits_before);

    let results = groups
        .delete_account_groups(commands, &context("delete-groups"))
        .await
        .unwrap();
    let [
        BatchResult::Completed(Ok(first)),
        BatchResult::Completed(Err(blocked)),
        BatchResult::Completed(Err(missing)),
        BatchResult::Completed(Ok(last)),
    ] = results.as_slice()
    else {
        panic!("expected both deletions, a key reference and a missing group");
    };
    assert_eq!(first, last);
    assert_eq!(first.get(), before + 1);
    assert_eq!(current_revision(&database.pool).await, first.get());
    assert_eq!(blocked.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(blocked.resource(), CLIENT_KEY_REFERENCE);
    assert_eq!(missing.kind(), AdminStoreErrorKind::NotFound);
    let kept: Vec<String> = sqlx::query_scalar("select id from account_groups")
        .fetch_all(&database.pool)
        .await
        .unwrap();
    assert_eq!(kept, [MIXED_GROUP]);
    let audited: Vec<String> = sqlx::query_scalar(
        "select entity_ref from admin_audit_events
         where admin_request_id = 'delete-groups' and action = 'delete'
           and entity_kind = 'account_group' and config_revision = $1
         order by entity_ref",
    )
    .bind(i64::try_from(first.get()).unwrap())
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(audited, [EMPTY_GROUP, OTHER]);
    assert_eq!(audit_count(&database.pool).await, audits_before + 2);
    database.close().await;
}

#[tokio::test]
async fn group_options_should_avoid_aggregate_tables_and_page_filtered_empty_groups() {
    let Some(database) = TestDatabase::create("account_group_options").await else {
        return;
    };
    for (id, name, enabled, created_at) in [
        (MIXED_GROUP, "Production Pool", true, "2026-01-01T00:00:00Z"),
        (EMPTY_GROUP, "Disabled Pool", false, "2026-01-02T00:00:00Z"),
        (
            "grp_00000000000000000000000000000003",
            "Unrelated",
            true,
            "2026-01-03T00:00:00Z",
        ),
    ] {
        sqlx::query(
            "insert into account_groups (id, name, color, enabled, created_at, updated_at)
             values ($1, $2, '#2563EBFF', $3, $4::text::timestamptz, $4::text::timestamptz)",
        )
        .bind(id)
        .bind(name)
        .bind(enabled)
        .bind(created_at)
        .execute(&database.pool)
        .await
        .expect("seed account group option");
    }
    let groups = PgAccountGroupRepository::new(
        database.pool.clone(),
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap(),
    );

    let mut locked_tables = database.pool.begin().await.expect("begin table lock");
    sqlx::query(
        "lock table account_group_accounts, client_api_key_groups, model_requests
         in access exclusive mode",
    )
    .execute(&mut *locked_tables)
    .await
    .expect("lock aggregate source tables");

    let first = tokio::time::timeout(
        Duration::from_secs(1),
        groups.list_account_group_options(AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(1).expect("page size"),
            search: Some("pool".to_owned()),
            enabled: None,
        }),
    )
    .await
    .expect("options query must not wait for aggregate source tables")
    .expect("list first account group option page");
    assert_eq!(first.total, 2);
    assert_eq!(first.items[0].id.as_str(), EMPTY_GROUP);
    assert!(!first.items[0].enabled);

    let second = groups
        .list_account_group_options(AccountGroupListQuery {
            page: 2,
            page_size: PageSize::new(1).expect("page size"),
            search: Some("POOL".to_owned()),
            enabled: None,
        })
        .await
        .expect("list second account group option page");
    assert_eq!(second.items[0].id.as_str(), MIXED_GROUP);

    let disabled = groups
        .list_account_group_options(AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(20).expect("page size"),
            search: None,
            enabled: Some(false),
        })
        .await
        .expect("list disabled account group options");
    assert_eq!(disabled.total, 1);
    assert_eq!(disabled.items[0].id.as_str(), EMPTY_GROUP);

    locked_tables.rollback().await.expect("release table locks");

    database.close().await;
}

#[tokio::test]
async fn group_costs_should_include_statusless_websocket_but_reject_statusless_http() {
    let Some(database) = TestDatabase::create("account_group_statusless_websocket_cost").await
    else {
        return;
    };
    seed_account(
        &database.pool,
        "acct_group_statusless",
        "openai",
        "Statusless Account",
    )
    .await;
    let groups = PgAccountGroupRepository::new(
        database.pool.clone(),
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap(),
    );
    groups
        .create_account_group(
            NewAccountGroup {
                permissions: Default::default(),
                model_access: Default::default(),
                fast_mode: FastMode::Default,
                id: group_id(EMPTY_GROUP),
                name: "Statusless Costs".to_owned(),
                description: None,
                color: group_color("#06B6D4CC"),
            },
            &context("create-statusless-cost-group"),
        )
        .await
        .expect("create statusless cost group");
    assign_accounts(&database.pool, EMPTY_GROUP, &["acct_group_statusless"]).await;
    for (request_id, cost_amount) in [
        ("req_group_http_success", "1.5"),
        ("req_group_statusless_websocket", "2"),
        ("req_group_statusless_http", "4"),
    ] {
        seed_group_cost_snapshot(
            &database.pool,
            request_id,
            "acct_group_statusless",
            &[EMPTY_GROUP],
            cost_amount,
        )
        .await;
    }
    sqlx::query(
        "update model_requests
         set client_transport = case id
               when 'req_group_statusless_websocket' then 'websocket'
               else 'http_sse'
             end,
             client_status_code = null
         where id in ('req_group_statusless_websocket', 'req_group_statusless_http')",
    )
    .execute(&database.pool)
    .await
    .expect("make account group requests statusless");

    let page = groups
        .list_account_groups(AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(20).expect("page size"),
            search: None,
            enabled: None,
        })
        .await
        .expect("list statusless cost group");

    assert_eq!(
        (
            page.items[0].usage.today_usd.as_str(),
            page.items[0].usage.retained_total_usd.as_str(),
        ),
        ("3.5", "3.5"),
    );

    database.close().await;
}

fn new_key(id: &str, group_ids: Vec<AccountGroupId>) -> NewClientKey {
    let marker = char::from(id.as_bytes().last().copied().unwrap_or(b'k'));
    NewClientKey {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        budget: Default::default(),
        id: client_key_id(id),
        name: id.to_owned(),
        label: None,
        group_ids,
        limits: RateLimits::unlimited(),
        plaintext: format!("sk_{}", marker.to_string().repeat(43)),
    }
}

fn group_id(value: &str) -> AccountGroupId {
    AccountGroupId::new(value).expect("valid account group ID")
}

fn group_color(value: &str) -> AccountGroupColor {
    AccountGroupColor::parse(value).expect("valid account group color")
}

fn client_key_id(value: &str) -> ClientApiKeyId {
    ClientApiKeyId::new(value).expect("valid client key ID")
}

fn context(request_id: &str) -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: request_id.to_owned(),
    }
}

async fn seed_account(pool: &sqlx::PgPool, id: &str, provider: &str, name: &str) {
    sqlx::query(
        "insert into provider_accounts (
           id, provider_kind, name, email, upstream_user_id, upstream_account_id,
           plan_type, authentication_kind, provider_credentials_json, credential_revision,
           has_refresh_token, access_token_expires_at, next_refresh_at, enabled,
           credential_state, credential_observed_at, created_at, updated_at
         ) values (
           $1, $2, $3, null, $1 || '-user', null, null, 'oauth', '{}'::jsonb, 1,
           false, null, null, true, 'ready', now(), now(), now()
         )",
    )
    .bind(id)
    .bind(provider)
    .bind(name)
    .execute(pool)
    .await
    .expect("seed provider account");
}

async fn assign_accounts(pool: &sqlx::PgPool, group_id: &str, account_ids: &[&str]) {
    for account_id in account_ids {
        sqlx::query(
            "insert into account_group_accounts (
               account_group_id, provider_account_id, created_at
             )
             values ($1, $2, now())",
        )
        .bind(group_id)
        .bind(account_id)
        .execute(pool)
        .await
        .expect("seed account group membership");
    }
}

async fn seed_group_cost_snapshot(
    pool: &sqlx::PgPool,
    request_id: &str,
    account_id: &str,
    routing_group_ids: &[&str],
    cost_amount: &str,
) {
    // 费用归属不依赖请求耗时，避免午夜后回退一分钟将今日夹具写入前一天
    let routing_group_refs: Vec<String> = routing_group_ids
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, provider_kind, provider_account_ref, upstream_model_id, upstream_transport, attempt_count, upstream_send_state, downstream_committed_at, outcome, client_status_code, upstream_status_code, total_tokens, cost_source, cost_amount, cost_currency, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           $1, 'key-group-history', 'responses', 'http_sse', 'gpt-group', 'openai', $2, 'gpt-group', 'http_sse', 1, 'sent', now(), 'succeeded', 200, 200, 10, 'provider_reported', $4::numeric, 'USD', now(), now() + interval '5 minutes', now(),
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'routing', jsonb_build_object(
             'scope', 'groups',
             'groupRefs', $3::text[],
             'groupNamesSnapshot', to_jsonb($3::text[]))))
         )",
    )
    .bind(request_id)
    .bind(account_id)
    .bind(routing_group_refs)
    .bind(cost_amount)
    .execute(pool)
    .await
    .expect("seed group cost snapshot");
}

async fn current_revision(pool: &sqlx::PgPool) -> u64 {
    let value =
        sqlx::query_scalar::<_, i64>("select config_revision from runtime_settings where id = 1")
            .fetch_one(pool)
            .await
            .expect("load config revision");
    u64::try_from(value).expect("positive config revision")
}

async fn audit_count(pool: &sqlx::PgPool) -> u64 {
    let value = sqlx::query_scalar::<_, i64>("select count(*) from admin_audit_events")
        .fetch_one(pool)
        .await
        .expect("count audit rows");
    u64::try_from(value).expect("non-negative audit count")
}

#[tokio::test]
async fn group_costs_follow_current_members_and_pending_source_replacements() {
    let Some(database) = TestDatabase::create("group_cost_current_members").await else {
        return;
    };
    seed_account(
        &database.pool,
        "acct_group_move",
        "openai",
        "Movable Account",
    )
    .await;
    let budget =
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap();
    let groups = PgAccountGroupRepository::new(database.pool.clone(), budget.clone());
    for id in [MIXED_GROUP, EMPTY_GROUP] {
        groups
            .create_account_group(
                NewAccountGroup {
                    permissions: Default::default(),
                    model_access: Default::default(),
                    fast_mode: FastMode::Default,
                    id: group_id(id),
                    name: id.to_owned(),
                    description: None,
                    color: group_color("#2563EBFF"),
                },
                &context("create-group-move-fixture"),
            )
            .await
            .unwrap();
    }
    assign_accounts(&database.pool, MIXED_GROUP, &["acct_group_move"]).await;
    seed_group_cost_snapshot(
        &database.pool,
        "req_group_move",
        "acct_group_move",
        &[MIXED_GROUP],
        "3.25",
    )
    .await;
    seed_group_cost_snapshot(
        &database.pool,
        "req_group_plugin",
        "acct_group_move",
        &[MIXED_GROUP],
        "100",
    )
    .await;
    sqlx::query("update model_requests set provider_kind='p-other',provider_origin='plugin' where id='req_group_plugin'")
        .execute(&database.pool).await.unwrap();
    sqlx::query(
        "update model_requests set started_at=now()-interval '2 hours' where id='req_group_move'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let worker =
        gateway_store::postgres::PgRequestAnalyticsRepository::new(database.pool.clone(), budget);
    let mut ready = false;
    for _ in 0..100 {
        worker.maintain(1000).await.unwrap();
        let status = worker.status().await.unwrap();
        if !status.building && status.pending_requests == 0 && status.pending_buckets == 0 {
            ready = true;
            break;
        }
    }
    assert!(ready, "group fixture must publish rollups");
    for days in [31_i64, 365, i64::from(u32::MAX)] {
        sqlx::query("update runtime_settings set usage_retention_days=$1")
            .bind(days)
            .execute(&database.pool)
            .await
            .unwrap();
        let costs = load_retained_group_costs(&groups).await;
        assert_eq!(costs[MIXED_GROUP], "3.25");
        assert_eq!(costs[EMPTY_GROUP], "0");
    }

    sqlx::query("update account_group_accounts set account_group_id=$1 where provider_account_id='acct_group_move'")
        .bind(EMPTY_GROUP).execute(&database.pool).await.unwrap();
    let costs = load_retained_group_costs(&groups).await;
    assert_eq!(
        costs[MIXED_GROUP], "0",
        "moving an account reattributes retained usage"
    );
    assert_eq!(costs[EMPTY_GROUP], "3.25");

    // 未再次运行 Worker，当前源费用和模型仍必须原子替换旧汇总贡献
    sqlx::query("update model_requests set cost_amount=7.5,upstream_model_id='updated-model' where id='req_group_move'")
        .execute(&database.pool).await.unwrap();
    let costs = load_retained_group_costs(&groups).await;
    assert_eq!(costs[EMPTY_GROUP], "7.5");
    sqlx::query("delete from model_requests where id='req_group_move'")
        .execute(&database.pool)
        .await
        .unwrap();
    let costs = load_retained_group_costs(&groups).await;
    assert_eq!(
        costs[EMPTY_GROUP], "0",
        "pending deletion must withdraw the old projected amount"
    );
    database.close().await;
}

async fn load_retained_group_costs(groups: &PgAccountGroupRepository) -> BTreeMap<String, String> {
    groups
        .list_account_groups(AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(20).unwrap(),
            search: None,
            enabled: None,
        })
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|group| {
            (
                group.id.to_string(),
                group.usage.retained_total_usd.to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn group_policies_preserve_omitted_values_and_publish_snapshot_facts() {
    use gateway_admin::model::account_groups::UpdateAccountGroup;
    let Some(database) = TestDatabase::create("group_policies").await else {
        return;
    };
    let repository = PgAccountGroupRepository::new(
        database.pool.clone(),
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap(),
    );
    let id = group_id(MIXED_GROUP);
    let denylist = gateway_core::account::AccountModelAccess::new(
        gateway_core::account::AccountModelAccessMode::Denylist,
        vec!["model-a".to_owned()],
    )
    .unwrap();
    repository
        .create_account_group(
            NewAccountGroup {
                permissions: GroupPermissions {
                    image_generation: false,
                    subagents: false,
                    sound: false,
                    video_understanding: true,
                    live: false,
                    transcription: false,
                },
                model_access: denylist.clone(),
                id: id.clone(),
                name: "Group policy".to_owned(),
                description: None,
                color: group_color("#2563EBFF"),
                fast_mode: FastMode::Disabled,
            },
            &context("create-policy"),
        )
        .await
        .unwrap();
    for (fast_mode, allowed, expected_mode, expected_allowed) in [
        (None, None, FastMode::Disabled, false),
        (Some(FastMode::Ultrafast), None, FastMode::Ultrafast, false),
        (None, Some(true), FastMode::Ultrafast, true),
        (Some(FastMode::Enabled), None, FastMode::Enabled, true),
        (None, Some(false), FastMode::Enabled, false),
        (Some(FastMode::Default), None, FastMode::Default, false),
        (Some(FastMode::Disabled), None, FastMode::Disabled, false),
    ] {
        let mutation = repository
            .update_account_group(
                UpdateAccountGroup {
                    permissions: gateway_admin::model::account_groups::GroupPermissionsPatch {
                        image_generation: allowed,
                        subagents: allowed,
                        sound: allowed,
                        video_understanding: allowed.map(|v| !v),
                        transcription: allowed,
                        ..Default::default()
                    },
                    model_access: allowed.map(|allowed| {
                        if allowed {
                            Default::default()
                        } else {
                            denylist.clone()
                        }
                    }),
                    id: id.clone(),
                    name: "Renamed policy".to_owned(),
                    description: None,
                    color: group_color("#2563EBFF"),
                    fast_mode,
                },
                &context("update-policy"),
            )
            .await
            .unwrap();
        let record = mutation.record.unwrap();
        assert_eq!(record.fast_mode, expected_mode);
        assert_eq!(
            record.permissions,
            GroupPermissions {
                image_generation: expected_allowed,
                subagents: expected_allowed,
                sound: expected_allowed,
                video_understanding: !expected_allowed,
                live: false,
                transcription: expected_allowed,
            }
        );
        let expected_models = if expected_allowed {
            Default::default()
        } else {
            denylist.clone()
        };
        assert_eq!(record.model_access, expected_models);
        let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
            .load_runtime_snapshot()
            .await
            .unwrap();
        assert_eq!(
            snapshot.config_revision.get(),
            mutation.config_revision.get()
        );
        let group = snapshot
            .account_groups
            .iter()
            .find(|group| group.id == id)
            .unwrap();
        assert_eq!(group.fast_mode, expected_mode);
        assert_eq!(group.permissions, record.permissions);
        assert_eq!(group.model_access, expected_models);
    }
    database.close().await;
}

#[tokio::test]
async fn group_policy_defaults_apply_to_groups_created_without_explicit_policies() {
    let Some(database) = TestDatabase::create("group_image_default").await else {
        return;
    };
    sqlx::query("insert into account_groups (id, name, color, created_at, updated_at) values ($1, $1, '#2563EBFF', now(), now())")
        .bind(EMPTY_GROUP).execute(&database.pool).await.unwrap();
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    let group = snapshot
        .account_groups
        .iter()
        .find(|group| group.id.as_str() == EMPTY_GROUP)
        .unwrap();
    assert_eq!(group.permissions, GroupPermissions::default());
    assert_eq!(
        group.model_access,
        gateway_core::account::AccountModelAccess::all()
    );
    database.close().await;
}

#[tokio::test]
async fn committed_group_mutations_succeed_when_the_usage_query_budget_is_exhausted() {
    let Some(database) = TestDatabase::create("account_group_projection_failure").await else {
        return;
    };
    // 持有者也要在等待预算内取得真实连接，名额耗尽由下方的通道控制
    let budget =
        ObservabilityQueryBudget::try_new(1, Duration::from_millis(100), Duration::from_secs(30))
            .unwrap();
    let held_budget = budget.clone();
    let held_pool = database.pool.clone();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        held_budget
            .run(
                &held_pool,
                "hold projection budget",
                |connection| async move {
                    entered.send(()).unwrap();
                    released.await.unwrap();
                    drop(connection);
                    Ok(())
                },
            )
            .await
    });
    waiting.await.unwrap();
    let groups = PgAccountGroupRepository::new(database.pool.clone(), budget);
    let id = AccountGroupId::new(MIXED_GROUP).unwrap();
    let before = current_revision(&database.pool).await;
    let created = groups
        .create_account_group(
            NewAccountGroup {
                id: id.clone(),
                name: "Committed".to_owned(),
                description: None,
                color: AccountGroupColor::parse("#2563EBFF").unwrap(),
                fast_mode: FastMode::Default,
                permissions: Default::default(),
                model_access: Default::default(),
            },
            &context("projection-create"),
        )
        .await
        .expect("create commits despite observation failure");
    assert!(created.record.is_none());
    let updated = groups
        .update_account_group(
            gateway_admin::model::account_groups::UpdateAccountGroup {
                id: id.clone(),
                name: "Updated".to_owned(),
                description: None,
                color: AccountGroupColor::parse("#2563EBFF").unwrap(),
                fast_mode: None,
                permissions: Default::default(),
                model_access: None,
            },
            &context("projection-update"),
        )
        .await
        .expect("update commits despite observation failure");
    assert!(updated.record.is_none());
    let disabled = groups
        .set_account_group_enabled(
            gateway_admin::model::account_groups::SetAccountGroupEnabled {
                id: id.clone(),
                enabled: false,
            },
            &context("projection-disable"),
        )
        .await
        .expect("disable commits despite observation failure");
    assert!(disabled.record.is_none());
    assert_eq!(current_revision(&database.pool).await, before + 3);
    assert_eq!(audit_count(&database.pool).await, 3);
    let persisted: (String, bool) =
        sqlx::query_as("select name, enabled from account_groups where id = $1")
            .bind(id.as_str())
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(persisted, ("Updated".to_owned(), false));
    release.send(()).unwrap();
    holder.await.unwrap().unwrap();
    database.close().await;
}
