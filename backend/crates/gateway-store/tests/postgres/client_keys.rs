//! 验证 Client Key 持久化的唯一性、原值保留与搜索脱敏

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use chrono::{TimeZone as _, Utc};
use gateway_admin::{
    model::client_keys::{
        ClientKeyCursorValue, ClientKeyListQuery as AdminClientKeyListQuery, ClientKeyPageSize,
        ClientKeySort, ClientKeySortField, SortDirection,
    },
    ports::store::ClientKeyStore as _,
};
use gateway_core::{
    engine::execution::ClientApiKeyUsageSink as _,
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    task::{DaemonTask as _, WorkerDaemonContext},
};
use gateway_store::postgres::{
    ClientApiKeyCursor, ClientApiKeyListQuery, ClientApiKeyRepository, NewClientApiKey,
    PgAdminClientKeyStore, PgClientApiKeyRepository, PgClientApiKeyUsageSink,
};

use super::TestDatabase;

const CREATED_DESC: ClientKeySort = ClientKeySort {
    field: ClientKeySortField::CreatedAt,
    direction: SortDirection::Desc,
};

#[tokio::test]
async fn peer_sharing_persists_across_reads_and_cannot_lose_its_group_scope() {
    use gateway_admin::{
        model::{
            MutationActor, MutationContext,
            account_groups::{AccountGroupColor, NewAccountGroup},
            client_keys::{NewClientKey, SetClientKeyEnabled, UpdateClientKey},
        },
        ports::store::{AccountGroupStore as _, AdminStoreErrorKind},
    };
    use gateway_core::{
        account::FastMode,
        policy::{ClientPeerSharing, RateLimits},
        routing::AccountGroupId,
    };
    use gateway_store::postgres::{
        ObservabilityQueryBudget, PgAccountGroupRepository, PgRuntimeSnapshotRepository,
        RuntimeSnapshotRepository as _,
    };
    let Some(database) = TestDatabase::create("peer_key_sharing").await else {
        return;
    };
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "peer-sharing-test".into(),
    };
    let group = AccountGroupId::new(format!("grp_{}", "2".repeat(32))).unwrap();
    let groups = PgAccountGroupRepository::new(
        database.pool.clone(),
        ObservabilityQueryBudget::try_new(4, Duration::from_secs(10), Duration::from_secs(10))
            .unwrap(),
    );
    groups
        .create_account_group(
            NewAccountGroup {
                id: group.clone(),
                name: "Shared".into(),
                description: None,
                color: AccountGroupColor::parse("#2563EBFF").unwrap(),
                fast_mode: FastMode::Default,
                permissions: Default::default(),
                model_access: Default::default(),
            },
            &context,
        )
        .await
        .unwrap();
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let sharing = ClientPeerSharing {
        enabled: true,
        share_pool: true,
        share_quota: true,
        share_plans: false,
    };
    let id = ClientApiKeyId::new("key_peer_shared").unwrap();
    store
        .create_client_key(
            NewClientKey {
                validity: Default::default(),
                peer_sharing: sharing,
                request_profile_overrides: Default::default(),
                id: id.clone(),
                name: "Peer".into(),
                label: None,
                group_ids: vec![group.clone()],
                limits: RateLimits::unlimited(),
                budget: Default::default(),
                plaintext: "synthetic-peer-sharing-key".into(),
            },
            &context,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .get_client_key(&id)
            .await
            .unwrap()
            .unwrap()
            .peer_sharing,
        sharing
    );
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(snapshot.client_api_keys[0].peer_sharing, sharing);
    let mut update = UpdateClientKey {
        validity: Default::default(),
        peer_sharing: None,
        request_profile_override_updates: Default::default(),
        id: id.clone(),
        name: "Renamed peer".into(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        daily_limit_usd: None,
        weekly_limit_usd: None,
    };
    let error = store
        .update_client_key(update.clone(), &context)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Invalid);
    assert_eq!(
        store
            .get_client_key(&id)
            .await
            .unwrap()
            .unwrap()
            .groups
            .len(),
        1
    );
    let error = store
        .batch_update_client_keys(
            gateway_admin::model::client_keys::BatchUpdateClientKeys {
                ids: vec![id.clone()],
                group_ids: Some(vec![]),
                enabled: Some(false),
                ..Default::default()
            },
            Box::new(|_| Ok(())),
            &context,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Invalid);
    assert!(store.get_client_key(&id).await.unwrap().unwrap().enabled);
    let (same_revision, _) = store
        .set_client_key_enabled(
            SetClientKeyEnabled {
                id: id.clone(),
                enabled: true,
            },
            &context,
        )
        .await
        .unwrap();
    update.group_ids = vec![group];
    let (rename_revision, updated) = store
        .update_client_key(update.clone(), &context)
        .await
        .unwrap();
    assert_eq!(updated.peer_sharing, sharing);
    let changes: Vec<Vec<String>> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where config_revision in ($1, $2) order by config_revision",
    )
    .bind(i64::try_from(same_revision.get()).unwrap())
    .bind(i64::try_from(rename_revision.get()).unwrap())
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(changes, [Vec::<String>::new(), vec!["name".to_owned()]]);
    update.group_ids.clear();
    update.peer_sharing = Some(ClientPeerSharing::default());
    let (_, updated) = store.update_client_key(update, &context).await.unwrap();
    assert!(!updated.peer_sharing.enabled);
    assert!(updated.groups.is_empty());
    database.close().await;
}

#[tokio::test]
async fn batch_key_deletion_commits_one_ordered_prefix_and_rolls_back_on_audit_failure() {
    use super::client_budgets::{context, key_id, seed};
    use gateway_admin::{
        model::{
            BatchResult::{Completed, Skipped},
            client_keys::DeleteClientKey,
        },
        ports::store::AdminStoreErrorKind,
    };

    let Some(database) = TestDatabase::create("batch_key_delete").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    for id in ["key_z", "key_m", "key_a"] {
        seed(&database, id, "0", "0").await;
    }
    let commands = || {
        ["key_z", "key_m", "key_missing", "key_a"]
            .into_iter()
            .map(|id| DeleteClientKey { id: key_id(id) })
            .collect()
    };
    let state = || async {
        sqlx::query_as::<_, (i64, Vec<String>, i64)>(
            "select config_revision, array(select id from client_api_keys order by id),
                    (select count(*) from admin_audit_events)
             from runtime_settings where id = 1",
        )
        .fetch_one(&database.pool)
        .await
        .unwrap()
    };
    let initial = state().await;
    sqlx::query("alter table admin_audit_events add constraint reject_key_delete check (entity_ref <> 'key_m')")
        .execute(&database.pool).await.unwrap();
    store
        .delete_client_keys(commands(), &context())
        .await
        .unwrap_err();
    assert_eq!(state().await, initial);
    sqlx::query("alter table admin_audit_events drop constraint reject_key_delete")
        .execute(&database.pool)
        .await
        .unwrap();

    let results = store
        .delete_client_keys(commands(), &context())
        .await
        .unwrap();
    let [
        Completed(Ok(first)),
        Completed(Ok(second)),
        Completed(Err(error)),
        Skipped,
    ] = results.as_slice()
    else {
        panic!("expected two deletions, one missing key and one skipped key");
    };
    assert_eq!(error.kind(), AdminStoreErrorKind::NotFound);
    assert_eq!(first, second);
    let revision = i64::try_from(first.get()).unwrap();
    assert_eq!(revision, initial.0 + 1);
    assert_eq!(
        state().await,
        (revision, vec!["key_a".to_owned()], initial.2 + 2)
    );
    let audits: Vec<String> = sqlx::query_scalar(
        "select entity_ref from admin_audit_events
         where action = 'delete' and entity_kind = 'client_api_key' and config_revision = $1
         order by entity_ref",
    )
    .bind(revision)
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(audits, ["key_m", "key_z"]);
    database.close().await;
}

#[tokio::test]
async fn batch_key_changes_preserve_unselected_fields_and_roll_back_the_whole_selection() {
    use gateway_admin::model::{
        MutationActor, MutationContext,
        client_keys::{BatchUpdateClientKeys, ClientPeerSharingPatch},
    };
    use gateway_admin::ports::store::AdminStoreErrorKind;
    use gateway_core::routing::AccountGroupId;

    let Some(database) = TestDatabase::create("batch_keys").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let ids = ["key_batch_a", "key_batch_b"].map(|id| ClientApiKeyId::new(id).unwrap());
    sqlx::query(
        "insert into client_api_keys (id, name, key, max_concurrency, peer_sharing_json, created_at, updated_at)
        select id, id, id, 7, jsonb_build_object('sharePool', id = $2), now(), now() from unnest($1::text[]) id",
    )
    .bind(ids.iter().map(|id| id.as_str()).collect::<Vec<_>>())
    .bind(ids[0].as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    let group = AccountGroupId::new(format!("grp_{}", "a".repeat(32))).unwrap();
    sqlx::query("insert into account_groups (id, name, color, created_at, updated_at) values ($1,'Batch','#000000FF',now(),now())")
        .bind(group.as_str()).execute(&database.pool).await.unwrap();
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "batch-keys".into(),
    };
    let mut command = BatchUpdateClientKeys {
        ids: ids.to_vec(),
        enabled: Some(false),
        group_ids: Some(vec![group.clone()]),
        peer_sharing: ClientPeerSharingPatch {
            enabled: Some(true),
            share_quota: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let first_revision = store
        .batch_update_client_keys(command.clone(), Box::new(|_| Ok(())), &context)
        .await
        .unwrap();
    for id in &ids {
        let record = store.get_client_key(id).await.unwrap().unwrap();
        assert!(!record.enabled);
        assert_eq!(record.groups[0].id, group);
        assert_eq!(record.limits.max_concurrency, 7);
        assert!(record.peer_sharing.enabled && record.peer_sharing.share_quota);
        assert_eq!(record.peer_sharing.share_pool, *id == ids[0]);
    }
    command.enabled = Some(true);
    command.group_ids = None;
    command
        .ids
        .push(ClientApiKeyId::new("key_missing").unwrap());
    assert_eq!(
        store
            .batch_update_client_keys(command.clone(), Box::new(|_| Ok(())), &context)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );
    command.ids = ids.to_vec();
    command.group_ids = Some(vec![
        AccountGroupId::new(format!("grp_{}", "b".repeat(32))).unwrap(),
    ]);
    assert_eq!(
        store
            .batch_update_client_keys(command.clone(), Box::new(|_| Ok(())), &context)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::NotFound
    );
    for id in &ids {
        let record = store.get_client_key(id).await.unwrap().unwrap();
        assert!(!record.enabled);
        assert_eq!(record.groups[0].id, group);
    }
    command.group_ids = None;
    command.peer_sharing.share_plans = Some(true);
    assert_eq!(
        store
            .batch_update_client_keys(command.clone(), Box::new(|_| Ok(())), &context)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::Invalid,
    );
    assert!(
        !store
            .get_client_key(&ids[0])
            .await
            .unwrap()
            .unwrap()
            .peer_sharing
            .share_plans
    );
    command.peer_sharing.share_plans = None;
    let second_revision = store
        .batch_update_client_keys(command.clone(), Box::new(|_| Ok(())), &context)
        .await
        .unwrap();
    assert_eq!(second_revision.get(), first_revision.get() + 1);
    // 第二次仍提交同一份共享设置，真正变化的只有启用状态
    let fields: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where config_revision = $1",
    )
    .bind(i64::try_from(second_revision.get()).unwrap())
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(fields, ["enabled"]);
    assert_eq!(
        store
            .get_client_key(&ids[0])
            .await
            .unwrap()
            .unwrap()
            .groups
            .len(),
        1
    );
    command.group_ids = Some(vec![]);
    command.enabled = None;
    command.peer_sharing.enabled = Some(false);
    store
        .batch_update_client_keys(command, Box::new(|_| Ok(())), &context)
        .await
        .unwrap();
    for id in &ids {
        let record = store.get_client_key(id).await.unwrap().unwrap();
        assert!(record.enabled && record.groups.is_empty());
        assert!(!record.peer_sharing.enabled);
        assert!(record.peer_sharing.share_quota);
    }
    let audits: i64 = sqlx::query_scalar("select count(*) from admin_audit_events where action='batch_update' and entity_kind='client_api_key'")
        .fetch_one(&database.pool).await.unwrap();
    assert_eq!(audits, 3);
    database.close().await;
}

#[tokio::test]
async fn batch_limits_and_profiles_keep_each_keys_budget_ledger_and_unselected_providers() {
    use super::client_budgets::{charge, context, key_id, seed, status};
    use gateway_admin::model::client_keys::BatchUpdateClientKeys;
    use gateway_core::{
        engine::budget::ClientBudgetPort as _, metering::Decimal, routing::ProviderKind,
    };
    use gateway_store::postgres::PgClientBudgetStore;

    let Some(database) = TestDatabase::create("batch_key_limits_profiles").await else {
        return;
    };
    let keys = ["key_bulk_a", "key_bulk_b"];
    let budgets = PgClientBudgetStore::new(database.pool.clone());
    let mut previous = Vec::new();
    for (key, amount) in keys.into_iter().zip(["1", "2.5"]) {
        seed(&database, key, "5", "20").await;
        sqlx::query(
            "update client_api_keys set requests_per_minute = 11,
               provider_request_profiles_json = jsonb_build_object(
                 'other', jsonb_build_object('version', $1::text), 'removed', '{}'::jsonb)
             where id = $1",
        )
        .bind(key)
        .execute(&database.pool)
        .await
        .unwrap();
        budgets.settle(charge(key, key, amount)).await.unwrap();
        previous.push(status(&database, key).await);
    }
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let removed = ProviderKind::new("removed").unwrap();
    let command = BatchUpdateClientKeys {
        ids: keys.map(key_id).to_vec(),
        daily_limit_usd: Some(Decimal::ZERO),
        max_concurrency: Some(9),
        requests_per_minute: Some(0),
        request_profile_override_updates: BTreeMap::from([(removed.clone(), None)]),
        ..Default::default()
    };
    let merge_profiles = Box::new(
        move |profiles: &mut gateway_admin::model::client_keys::ProviderRequestProfileOverrides| {
            assert!(profiles.remove(&removed).is_some());
            Ok(())
        },
    );
    store
        .batch_update_client_keys(command, merge_profiles, &context())
        .await
        .unwrap();

    for (key, mut expected) in keys.into_iter().zip(previous) {
        let record = store.get_client_key(&key_id(key)).await.unwrap().unwrap();
        expected.limits.daily_usd = Decimal::ZERO;
        assert_eq!(record.budget, expected);
        assert_eq!(record.name, key);
        assert!(record.label.is_none());
        assert_eq!(record.limits.max_concurrency, 9);
        assert_eq!(record.limits.requests_per_minute, 0);
        assert_eq!(record.request_profile_overrides.len(), 1);
        let other = &record.request_profile_overrides[&ProviderKind::new("other").unwrap()];
        assert_eq!(other.expose_to_provider()["version"], key);
    }
    database.close().await;
}

#[tokio::test]
async fn custom_keys_persist_exactly_and_keep_short_keys_masked() {
    use gateway_admin::model::{MutationActor, MutationContext, client_keys::NewClientKey};
    use gateway_core::policy::RateLimits;
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};

    let Some(database) = TestDatabase::create("custom_keys").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "custom-key-test".to_owned(),
    };
    let long_key: String = (0..160)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .collect();
    let values = [
        "q".to_owned(),
        "abc".to_owned(),
        "sk-custom/key+value=:!@\\".to_owned(),
        long_key,
    ];
    for (index, key) in values.iter().enumerate() {
        let id = ClientApiKeyId::new(format!("key_custom_{index}")).unwrap();
        let (_, record) = store
            .create_client_key(
                NewClientKey {
                    validity: Default::default(),
                    peer_sharing: Default::default(),
                    request_profile_overrides: Default::default(),
                    id: id.clone(),
                    name: format!("Custom {index}"),
                    label: None,
                    group_ids: Vec::new(),
                    limits: RateLimits {
                        max_concurrency: 3,
                        requests_per_minute: 25,
                    },
                    budget: Default::default(),
                    plaintext: key.clone(),
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(record.prefix.len(), 10.min(key.len() / 2));
        assert_ne!(record.prefix, *key);
        let revealed = store.reveal_client_key(&id).await.unwrap().unwrap();
        assert_eq!(revealed.expose_for_response(), key);
    }
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(snapshot.client_api_keys.len(), values.len());
    for key in &values {
        let record = snapshot
            .client_api_keys
            .iter()
            .find(|item| item.plaintext_key.expose_for_auth() == key)
            .unwrap();
        assert_eq!(record.limits.max_concurrency, 3);
    }
    database.close().await;
}

#[tokio::test]
async fn duplicate_custom_keys_conflict_atomically_without_extra_audits() {
    use gateway_admin::{
        model::{MutationActor, MutationContext, client_keys::NewClientKey},
        ports::store::AdminStoreErrorKind,
    };
    use gateway_core::policy::RateLimits;

    let Some(database) = TestDatabase::create("duplicate_keys").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "duplicate-test".to_owned(),
    };
    let key = "custom-key-case-sensitive!";
    let command = |id: &str| NewClientKey {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        id: ClientApiKeyId::new(id).unwrap(),
        name: id.to_owned(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        budget: Default::default(),
        plaintext: key.to_owned(),
    };
    let (first, second) = tokio::join!(
        store.create_client_key(command("key_first"), &context),
        store.create_client_key(command("key_second"), &context)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let error = first.err().or_else(|| second.err()).unwrap();
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
    assert!(!format!("{error:?}").contains(key));
    let counts: (i64, i64) = sqlx::query_as(
        "select (select count(*) from client_api_keys), (select count(*) from admin_audit_events)",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
    let mut different_case = command("key_case_sensitive");
    different_case.plaintext = key.to_uppercase();
    store
        .create_client_key(different_case, &context)
        .await
        .unwrap();
    database.close().await;
}

#[tokio::test]
async fn client_key_names_are_checked_atomically_on_create_and_rename() {
    use gateway_admin::{
        model::{
            MutationActor, MutationContext,
            client_keys::{NewClientKey, UpdateClientKey},
        },
        ports::store::AdminStoreErrorKind,
    };
    use gateway_core::policy::RateLimits;

    let Some(database) = TestDatabase::create("duplicate_key_names").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "duplicate-name-test".to_owned(),
    };
    let create = |id: &str, name: &str| NewClientKey {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        id: ClientApiKeyId::new(id).unwrap(),
        name: name.to_owned(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        budget: Default::default(),
        plaintext: format!("synthetic-credential-{id}"),
    };
    let update = |id: ClientApiKeyId, name: &str| UpdateClientKey {
        validity: Default::default(),
        peer_sharing: None,
        request_profile_override_updates: Default::default(),
        id,
        name: name.to_owned(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        daily_limit_usd: None,
        weekly_limit_usd: None,
    };
    let (first, second) = tokio::join!(
        store.create_client_key(create("key_name_first", "Production"), &context),
        store.create_client_key(create("key_name_second", " production "), &context),
    );
    let (winner, conflict) = match (first, second) {
        (Ok((_, record)), Err(error)) | (Err(error), Ok((_, record))) => (record, error),
        results => panic!("expected one committed create: {results:?}"),
    };
    assert_eq!(conflict.kind(), AdminStoreErrorKind::DuplicateName);
    assert_eq!(winner.name.trim(), winner.name);
    let counts: (i64, i64) = sqlx::query_as(
        "select (select count(*) from client_api_keys), (select count(*) from admin_audit_events)",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));

    let (revision, _) = store
        .update_client_key(update(winner.id.clone(), "PRODUCTION"), &context)
        .await
        .unwrap();
    let (_, other) = store
        .create_client_key(create("key_name_other", "Staging"), &context)
        .await
        .unwrap();
    let error = store
        .update_client_key(update(other.id.clone(), " production "), &context)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::DuplicateName);
    let unchanged = store.reveal_client_key(&other.id).await.unwrap().unwrap();
    assert_eq!(unchanged.record.name, "Staging");
    let persisted_revision: i64 =
        sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(persisted_revision as u64, revision.get() + 1);

    let (first, second) = tokio::join!(
        store.update_client_key(update(winner.id, "Shared"), &context),
        store.update_client_key(update(other.id, "SHARED"), &context),
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(
        first.err().or_else(|| second.err()).unwrap().kind(),
        AdminStoreErrorKind::DuplicateName
    );
    database.close().await;
}

#[tokio::test]
async fn client_key_search_matches_names_and_labels_but_never_credential_values() {
    let Some(database) = TestDatabase::create("key_name_search").await else {
        return;
    };
    let generated = format!("sk_{}", "K".repeat(43));
    for (id, name, key) in [
        ("key_generated", "Production", generated.as_str()),
        ("key_custom", r"生产_%专用\测试", "custom-token+/123"),
    ] {
        sqlx::query(
            "insert into client_api_keys (id, name, label, key, created_at, updated_at)
            values ($1, $2, 'backend label', $3, now(), now())",
        )
        .bind(id)
        .bind(name)
        .bind(key)
        .execute(&database.pool)
        .await
        .unwrap();
    }
    let repository = PgClientApiKeyRepository::new(database.pool.clone());
    for (search, expected) in [
        ("PROD", 1),
        ("DUCt", 1),
        ("tion", 1),
        ("生产_%", 1),
        ("_%专", 1),
        ("%", 1),
        ("_", 1),
        (r"\", 1),
        ("生产X", 0),
        ("backend", 2),
        ("END LAB", 2),
        ("label", 2),
        (generated.as_str(), 0),
        (&generated[..10], 0),
        ("custom-token+/123", 0),
        ("custom-", 0),
    ] {
        let page = repository
            .list_client_api_keys(ClientApiKeyListQuery {
                cursor: None,
                page_size: 10,
                search: Some(search.to_owned()),
                sort: CREATED_DESC,
            })
            .await
            .unwrap();
        assert_eq!(page.total, expected, "search: {search}");
        assert_eq!(page.items.len() as u64, expected);
    }
    database.close().await;
}

#[tokio::test]
async fn client_key_list_uses_safe_keyset_search_and_filtered_total() {
    let Some(database) = TestDatabase::create("client_key_page").await else {
        return;
    };
    for (index, label) in ["alpha", "needle", "omega"].into_iter().enumerate() {
        let id = format!("key_page_{index}");
        let key = format!(
            "sk_{}",
            char::from(b'a' + index as u8).to_string().repeat(43)
        );
        sqlx::query(
            "insert into client_api_keys (
               id, name, label, key, enabled, max_concurrency, requests_per_minute,
               created_at, updated_at
             ) values ($1, $2, $2, $3, true, 0, 0,
                       now() - ($4::bigint * interval '1 minute'), now())",
        )
        .bind(id)
        .bind(label)
        .bind(key)
        .bind(index as i64)
        .execute(&database.pool)
        .await
        .expect("seed paged client key");
    }
    let repository = PgClientApiKeyRepository::new(database.pool.clone());
    let first = repository
        .list_client_api_keys(ClientApiKeyListQuery {
            cursor: None,
            page_size: 2,
            search: None,
            sort: CREATED_DESC,
        })
        .await
        .expect("first client key page");
    assert_eq!(first.total, 3);
    assert_eq!(first.items.len(), 2);
    assert!(first.next_cursor.is_some());
    let second = repository
        .list_client_api_keys(ClientApiKeyListQuery {
            cursor: first.next_cursor,
            page_size: 2,
            search: None,
            sort: CREATED_DESC,
        })
        .await
        .expect("second client key page");
    assert_eq!(second.total, 3);
    assert_eq!(second.items.len(), 1);

    let searched = repository
        .list_client_api_keys(ClientApiKeyListQuery {
            cursor: None,
            page_size: 10,
            search: Some("needle".to_owned()),
            sort: CREATED_DESC,
        })
        .await
        .expect("searched client key page");
    assert_eq!(searched.total, 1);
    assert_eq!(searched.items[0].label.as_deref(), Some("needle"));
    assert_eq!(searched.items[0].prefix.len(), 10);
    database.close().await;
}

#[test]
fn client_key_cursor_is_bound_to_one_sort_contract() {
    let created_sort = CREATED_DESC;
    assert!(
        ClientApiKeyListQuery {
            cursor: None,
            page_size: u16::MAX,
            search: None,
            sort: created_sort,
        }
        .validate()
        .is_ok()
    );
    let cursor = ClientApiKeyCursor::new(
        created_sort,
        ClientKeyCursorValue::CreatedAt(chrono::Utc::now()),
        "key-cursor",
    )
    .expect("valid cursor");
    let query = ClientApiKeyListQuery {
        cursor: Some(cursor),
        page_size: 10,
        search: None,
        sort: ClientKeySort {
            field: ClientKeySortField::Name,
            direction: SortDirection::Asc,
        },
    };
    assert!(query.validate().is_err());
    assert!(
        ClientApiKeyCursor::new(
            created_sort,
            ClientKeyCursorValue::Enabled(true),
            "key-cursor",
        )
        .is_err()
    );
}

#[tokio::test]
async fn admin_client_key_adapter_should_preserve_the_full_nonzero_u16_page_size() {
    let Some(database) = TestDatabase::create("admin_client_key_max_page").await else {
        return;
    };
    let page = PgAdminClientKeyStore::new(database.pool.clone())
        .list_client_keys(AdminClientKeyListQuery {
            cursor: None,
            page_size: ClientKeyPageSize::new(u16::MAX).expect("maximum page size"),
            search: None,
            sort: ClientKeySort {
                field: ClientKeySortField::CreatedAt,
                direction: SortDirection::Desc,
            },
        })
        .await
        .expect("maximum Client Key page size");

    assert_eq!(page.total, 0);
    assert!(page.items.is_empty());
    database.close().await;
}

#[tokio::test]
async fn client_key_options_filter_bindings_before_paging_with_tied_timestamps() {
    use gateway_admin::model::client_keys::ClientKeyOptionsQuery;
    use gateway_core::routing::AccountGroupId;

    let Some(database) = TestDatabase::create("client_key_options").await else {
        return;
    };
    let group = AccountGroupId::new(format!("grp_{}", "a".repeat(32))).unwrap();
    sqlx::query(
        "insert into account_groups (id, name, color, created_at, updated_at)
         values ($1, 'Options', '#123456FF', now(), now())",
    )
    .bind(group.as_str())
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into client_api_keys (id, name, key, enabled, created_at, updated_at)
         select 'key_' || lpad(n::text, 5, '0'), 'Name ' || n, 'test-' || n, n != 5, now(), now()
         from generate_series(1, 10000) n",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into client_api_key_groups (client_api_key_id, account_group_id, created_at)
         select id, $1, now() from client_api_keys where id in ('key_00001','key_00005','key_06230')",
    )
    .bind(group.as_str())
    .execute(&database.pool)
    .await
    .unwrap();

    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let mut query = ClientKeyOptionsQuery {
        group_id: Some(group),
        cursor: None,
        page_size: ClientKeyPageSize::new(200).unwrap(),
    };
    let all = store.list_client_key_options(query.clone()).await.unwrap();
    assert_eq!(
        all.items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["key_06230", "key_00005", "key_00001"]
    );
    assert!(all.next_cursor.is_none());
    assert!(!all.items[1].enabled);
    assert_eq!(all.items[1].name, "Name 5");
    assert_eq!(all.items[1].prefix, "tes");

    query.page_size = ClientKeyPageSize::new(2).unwrap();
    let first = store.list_client_key_options(query.clone()).await.unwrap();
    assert_eq!(first.items, all.items[..2]);
    query.cursor = first.next_cursor;
    let last = store.list_client_key_options(query.clone()).await.unwrap();
    assert_eq!(last.items, all.items[2..]);
    assert!(last.next_cursor.is_none());

    query.cursor = None;
    query.group_id = None;
    let global = store.list_client_key_options(query).await.unwrap();
    assert_eq!(global.items[0].id.as_str(), "key_10000");
    assert!(global.next_cursor.is_some());
    database.close().await;
}

#[tokio::test]
async fn client_key_database_sort_is_stable_and_keeps_null_last_used_at_last() {
    let Some(database) = TestDatabase::create("client_key_sort").await else {
        return;
    };
    for (index, (id, name, enabled, created_at, last_used_at)) in [
        ("key_sort_a", "Zulu", false, "2026-01-01T00:00:00Z", None),
        (
            "key_sort_b",
            "alpha",
            true,
            "2026-01-02T00:00:00Z",
            Some("2026-01-03T00:00:00Z"),
        ),
        (
            "key_sort_c",
            "Beta",
            false,
            "2026-01-03T00:00:00Z",
            Some("2026-01-01T00:00:00Z"),
        ),
        ("key_sort_d", "beta", true, "2026-01-03T00:00:00Z", None),
    ]
    .into_iter()
    .enumerate()
    {
        sqlx::query(
            "insert into client_api_keys (
               id, name, key, enabled, max_concurrency, requests_per_minute,
               last_used_at, created_at, updated_at
             ) values ($1, $2, $3, $4, 0, 0, $5::timestamptz, $6::timestamptz,
                       $6::timestamptz)",
        )
        .bind(id)
        .bind(name)
        .bind(format!(
            "sk_{}",
            char::from(b'a' + index as u8).to_string().repeat(43)
        ))
        .bind(enabled)
        .bind(last_used_at)
        .bind(created_at)
        .execute(&database.pool)
        .await
        .expect("seed sorted client key");
    }
    let repository = PgClientApiKeyRepository::new(database.pool.clone());
    use ClientKeySortField::{CreatedAt, Enabled, LastUsedAt, Name};
    use SortDirection::{Asc, Desc};
    let [a, b, c, d] = ["key_sort_a", "key_sort_b", "key_sort_c", "key_sort_d"];
    for (field, direction, expected) in [
        (Name, Asc, [b, c, d, a]),
        (Name, Desc, [a, d, c, b]),
        (Enabled, Asc, [a, c, b, d]),
        (Enabled, Desc, [d, b, c, a]),
        (CreatedAt, Asc, [a, b, c, d]),
        (CreatedAt, Desc, [d, c, b, a]),
        (LastUsedAt, Asc, [c, b, a, d]),
        (LastUsedAt, Desc, [b, c, d, a]),
    ] {
        let sort = ClientKeySort { field, direction };
        let mut cursor = None;
        let mut ids = Vec::new();
        for _ in 0..expected.len() {
            let page = repository
                .list_client_api_keys(ClientApiKeyListQuery {
                    cursor,
                    page_size: 1,
                    search: None,
                    sort,
                })
                .await
                .expect("sorted client key page");
            ids.extend(page.items.into_iter().map(|item| item.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids, expected, "{sort:?}");
        assert!(cursor.is_none(), "unexpected extra page for {sort:?}");
    }
    database.close().await;
}

#[tokio::test]
async fn client_key_usage_touch_should_preserve_the_latest_observed_timestamp() {
    let Some(database) = TestDatabase::create("client_key_usage_touch").await else {
        return;
    };
    sqlx::query(
        "insert into client_api_keys (
           id, name, key, enabled, max_concurrency, requests_per_minute,
           created_at, updated_at
         ) values ('key_usage_touch', 'usage', $1, true, 0, 0, now(), now())",
    )
    .bind(format!("sk_{}", "t".repeat(43)))
    .execute(&database.pool)
    .await
    .expect("seed client key");
    let repository = PgClientApiKeyRepository::new(database.pool.clone());
    let first = Utc
        .with_ymd_and_hms(2026, 7, 24, 0, 0, 0)
        .single()
        .expect("first timestamp");
    let latest = Utc
        .with_ymd_and_hms(2026, 7, 24, 0, 0, 1)
        .single()
        .expect("latest timestamp");
    repository
        .touch_client_api_keys(&BTreeMap::from([("key_usage_touch".to_owned(), first)]))
        .await
        .expect("record first API Key use");
    repository
        .touch_client_api_keys(&BTreeMap::from([("key_usage_touch".to_owned(), latest)]))
        .await
        .expect("record latest API Key use");

    let record = repository
        .get_client_api_key("key_usage_touch")
        .await
        .expect("load API Key")
        .expect("client key exists");
    assert_eq!(record.last_used_at, Some(latest));
    database.close().await;
}

#[tokio::test]
async fn client_key_usage_daemon_should_flush_pending_touch_on_shutdown() {
    let Some(database) = TestDatabase::create("client_key_usage_daemon").await else {
        return;
    };
    sqlx::query(
        "insert into client_api_keys (
           id, name, key, enabled, max_concurrency, requests_per_minute,
           created_at, updated_at
         ) values ('key_usage_daemon', 'usage', $1, true, 0, 0, now(), now())",
    )
    .bind(format!("sk_{}", "u".repeat(43)))
    .execute(&database.pool)
    .await
    .expect("seed client key");

    let (sink, writer) =
        PgClientApiKeyUsageSink::with_flush_delay(database.pool.clone(), Duration::from_secs(60));
    let writer = Arc::new(writer);
    let cancellation = CancellationToken::new();
    let task = {
        let writer = Arc::clone(&writer);
        let cancellation = cancellation.clone();
        tokio::spawn(async move { writer.run(WorkerDaemonContext::new(cancellation)).await })
    };
    sink.record_used(&ClientApiKeyId::new("key_usage_daemon").expect("valid client API Key ID"));
    cancellation.cancel();
    task.await
        .expect("join client key usage daemon")
        .expect("stop client key usage daemon");

    let last_used_at: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "select last_used_at from client_api_keys where id = 'key_usage_daemon'",
    )
    .fetch_one(&database.pool)
    .await
    .expect("load client key last-used timestamp");
    assert!(last_used_at.is_some());
    database.close().await;
}

#[tokio::test]
async fn dedicated_reveal_returns_plaintext_without_debug_exposure() {
    let Some(database) = TestDatabase::create("client_key_reveal").await else {
        return;
    };
    let plaintext = format!("sk_{}", "r".repeat(43));
    sqlx::query(
        "insert into client_api_keys (
           id, name, key, enabled, max_concurrency, requests_per_minute,
           created_at, updated_at
         ) values ('key_reveal', 'reveal', $1, true, 1, 2, now(), now())",
    )
    .bind(&plaintext)
    .execute(&database.pool)
    .await
    .expect("seed revealed client key");
    let revealed = PgClientApiKeyRepository::new(database.pool.clone())
        .reveal_client_api_key("key_reveal")
        .await
        .expect("reveal client key")
        .expect("revealed key exists");
    assert_eq!(revealed.key, plaintext);
    assert!(!format!("{revealed:?}").contains(&plaintext));
    database.close().await;
}

#[test]
fn new_client_key_accepts_generated_format_and_redacts_plaintext() {
    let key = NewClientApiKey {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        budget: Default::default(),
        id: "key-1".to_owned(),
        name: "default".to_owned(),
        label: None,
        group_ids: Vec::new(),
        key: format!("sk_{}", "s".repeat(43)),
        max_concurrency: 0,
        requests_per_minute: 0,
    };
    key.validate().expect("generated client key");
    assert!(!format!("{key:?}").contains(&key.key));
}

#[tokio::test]
async fn session_key_status_checks_the_exact_current_enabled_record() {
    let Some(database) = TestDatabase::create("session_key_status").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let key = ClientApiKeyId::new("key-session-test").unwrap();
    assert!(!store.is_enabled(&key).await.unwrap());
    sqlx::query("insert into client_api_keys (id, name, key, enabled, created_at, updated_at) values ($1, 'Session test', 'synthetic-session-status-key', true, now(), now())")
        .bind(key.as_str()).execute(&database.pool).await.unwrap();
    assert!(store.is_enabled(&key).await.unwrap());
    assert!(
        !store
            .is_enabled(&ClientApiKeyId::new("other-key").unwrap())
            .await
            .unwrap()
    );
    sqlx::query("update client_api_keys set enabled = false where id = $1")
        .bind(key.as_str())
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(!store.is_enabled(&key).await.unwrap());
    sqlx::query("delete from client_api_keys where id = $1")
        .bind(key.as_str())
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(!store.is_enabled(&key).await.unwrap());
    database.close().await;
}

#[tokio::test]
async fn key_profile_override_roundtrips_and_explicit_clear_restores_inheritance() {
    use gateway_admin::model::{
        MutationActor, MutationContext,
        client_keys::{NewClientKey, UpdateClientKey},
    };
    use gateway_admin::ports::store::AdminStoreErrorKind;
    use gateway_core::{account::OpaqueProviderData, policy::RateLimits, routing::ProviderKind};
    use gateway_store::postgres::{PgRuntimeSnapshotRepository, RuntimeSnapshotRepository};
    let Some(database) = TestDatabase::create("key_profiles").await else {
        return;
    };
    let store = PgAdminClientKeyStore::new(database.pool.clone());
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "profile-test".to_owned(),
    };
    let profile = OpaqueProviderData::new(
        serde_json::json!({"client":"cli","platform":"linux","versionMode":"latest"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let id = ClientApiKeyId::new("key_profile").unwrap();
    let openai = ProviderKind::new("openai").unwrap();
    let xai = ProviderKind::new("xai").unwrap();
    let (_, record) = store
        .create_client_key(
            NewClientKey {
                validity: Default::default(),
                peer_sharing: Default::default(),
                id: id.clone(),
                name: "profile".to_owned(),
                label: None,
                group_ids: vec![],
                limits: RateLimits::unlimited(),
                budget: Default::default(),
                plaintext: "synthetic-profile-test-key".to_owned(),
                request_profile_overrides: BTreeMap::from([
                    (openai.clone(), profile.clone()),
                    (xai.clone(), profile.clone()),
                ]),
            },
            &context,
        )
        .await
        .unwrap();
    assert_eq!(
        record.request_profile_overrides.get(&openai),
        Some(&profile)
    );
    assert_eq!(record.request_profile_overrides.get(&xai), Some(&profile));
    let update = |override_value: Option<Option<OpaqueProviderData>>| UpdateClientKey {
        validity: Default::default(),
        peer_sharing: None,
        id: id.clone(),
        name: "profile".to_owned(),
        label: None,
        group_ids: vec![],
        limits: RateLimits::unlimited(),
        daily_limit_usd: None,
        weekly_limit_usd: None,
        request_profile_override_updates: override_value
            .map(|profile| BTreeMap::from([(openai.clone(), profile)]))
            .unwrap_or_default(),
    };
    let mut over_limit = update(None);
    for n in 0..255 {
        over_limit.request_profile_override_updates.insert(
            ProviderKind::new(format!("provider.{n}")).unwrap(),
            Some(profile.clone()),
        );
    }
    assert_eq!(
        store
            .update_client_key(over_limit, &context)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::Invalid,
    );
    let (unchanged_revision, unchanged) = store
        .update_client_key(update(None), &context)
        .await
        .unwrap();
    let unchanged_fields: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where config_revision = $1",
    )
    .bind(i64::try_from(unchanged_revision.get()).unwrap())
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert!(unchanged_fields.is_empty());
    assert_eq!(unchanged.request_profile_overrides.len(), 2);
    assert_eq!(
        unchanged.request_profile_overrides.get(&openai),
        Some(&profile)
    );
    assert_eq!(
        unchanged.request_profile_overrides.get(&xai),
        Some(&profile)
    );
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert_eq!(
        snapshot.client_api_keys[0].request_profiles.values().next(),
        Some(&profile)
    );
    assert_eq!(
        snapshot.client_api_keys[0].request_profiles.get(&xai),
        Some(&profile)
    );
    let mut clear_xai = update(None);
    clear_xai
        .request_profile_override_updates
        .insert(xai.clone(), None);
    let (revision, cleared_xai) = store.update_client_key(clear_xai, &context).await.unwrap();
    let fields: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where config_revision = $1",
    )
    .bind(i64::try_from(revision.get()).unwrap())
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(fields, ["provider_request_profiles_json"]);
    assert!(!cleared_xai.request_profile_overrides.contains_key(&xai));
    assert_eq!(
        cleared_xai.request_profile_overrides.get(&openai),
        Some(&profile)
    );
    let (_, cleared) = store
        .update_client_key(update(Some(None)), &context)
        .await
        .unwrap();
    assert!(!cleared.request_profile_overrides.contains_key(&openai));
    let snapshot = PgRuntimeSnapshotRepository::new(database.pool.clone())
        .load_runtime_snapshot()
        .await
        .unwrap();
    assert!(snapshot.client_api_keys[0].request_profiles.is_empty());
    database.close().await;
}
