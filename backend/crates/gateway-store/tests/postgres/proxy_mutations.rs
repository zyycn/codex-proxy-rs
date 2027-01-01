//! 代理集合写入的版本、引用冲突、去重与审计回滚

use gateway_admin::{
    model::{
        BatchResult::Completed,
        Revision,
        proxies::{DeleteProxy, NewProxy},
    },
    ports::{
        proxy::{PROXY_UPDATE_SOURCE, ProxyStore},
        store::AdminStoreErrorKind,
    },
};
use gateway_core::account::OutboundProxy;
use gateway_store::postgres::{
    PgProviderAccountRepository, PgProxyRepository, ProviderAccountRepository,
};

use super::{TestDatabase, provider_accounts::account, proxies::context};

async fn revision_and_audits(db: &TestDatabase) -> (i64, i64) {
    sqlx::query_as(
        "select config_revision, (select count(*) from admin_audit_events)
         from runtime_settings where id = 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn batch_proxy_creation_deduplicates_urls_and_audits_each_new_proxy_at_one_revision() {
    let Some(db) = TestDatabase::create("proxy_batch_create").await else {
        return;
    };
    let store = PgProxyRepository::new(db.pool.clone());
    let command = |name: &str, url: &str| NewProxy {
        name: name.to_owned(),
        proxy: OutboundProxy::parse(url).unwrap(),
        auto_location: false,
        location: None,
        test: None,
    };
    let (before, audits) = revision_and_audits(&db).await;
    let results = store
        .create(
            vec![
                command("first", "http://127.0.0.1:18081"),
                command("duplicate", "http://127.0.0.1:18081/"),
                command("second", "http://127.0.0.1:18080"),
            ],
            &context(),
        )
        .await
        .unwrap();
    let [Ok(first), Err(duplicate), Ok(second)] = results.as_slice() else {
        panic!("同一地址应仅首次创建成功，实际为 {results:?}");
    };
    assert_eq!(duplicate.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(first.record.name, "first");
    assert_eq!(second.record.name, "second");
    assert_eq!(first.record.proxy.expose_url(), "http://127.0.0.1:18081/");
    assert_eq!(second.record.proxy.expose_url(), "http://127.0.0.1:18080/");
    assert_ne!(first.record.id, second.record.id);
    assert_eq!(first.config_revision, second.config_revision);
    let revision = i64::try_from(first.config_revision.get()).unwrap();
    assert_eq!(revision, before + 1);
    assert_eq!(revision_and_audits(&db).await, (revision, audits + 2));

    let repeated = store
        .create(
            vec![
                command("retry-second", "http://127.0.0.1:18080"),
                command("retry-first", "http://127.0.0.1:18081"),
            ],
            &context(),
        )
        .await
        .unwrap();
    assert!(matches!(repeated.as_slice(), [Err(a), Err(b)]
        if a.kind() == AdminStoreErrorKind::Conflict && b.kind() == AdminStoreErrorKind::Conflict));
    assert_eq!(revision_and_audits(&db).await, (revision, audits + 2));
    let saved: Vec<(String, String, i64)> = sqlx::query_as(
        "select p.name, p.id, e.config_revision from outbound_proxies p
         left join admin_audit_events e on e.entity_ref = p.id
           and e.entity_kind = 'outbound_proxy' and e.action = 'create'
         order by p.name",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        [
            ("first".to_owned(), first.record.id.clone(), revision),
            ("second".to_owned(), second.record.id.clone(), revision),
        ]
    );
    db.close().await;
}

async fn bound_proxy(db: &TestDatabase, name: &str, port: u16) -> DeleteProxy {
    // 代理事务锁按 ID 在整个数据库中生效，不随测试 schema 隔离
    let id = format!("proxy_{name}_{}", uuid::Uuid::new_v4().simple());
    let proxy = OutboundProxy::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    sqlx::query("insert into outbound_proxies (id, name, proxy_url) values ($1, $2, $3)")
        .bind(&id)
        .bind(name)
        .bind(proxy.expose_url())
        .execute(&db.pool)
        .await
        .unwrap();
    let mut input = account(&format!("acct_{name}"), name);
    input.outbound_proxy = Some(proxy);
    PgProviderAccountRepository::new(db.pool.clone())
        .insert_provider_account(input)
        .await
        .unwrap();
    DeleteProxy {
        id,
        revision: Revision::new(1).unwrap(),
    }
}

#[tokio::test]
async fn mixed_proxy_deletion_detaches_and_audits_only_successes_at_one_revision() {
    let Some(db) = TestDatabase::create("mixed_proxy_delete").await else {
        return;
    };
    let store = PgProxyRepository::new(db.pool.clone());
    let first = bound_proxy(&db, "a", 18080).await;
    let second = bound_proxy(&db, "b", 18081).await;
    let referenced = bound_proxy(&db, "referenced", 18082).await;
    let stale = bound_proxy(&db, "stale", 18083).await;
    sqlx::query(
        "insert into plugin_update_sources (plugin_id, source_json, outbound_proxy_id)
         values ('test.example', '{}', $1)",
    )
    .bind(&referenced.id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("update outbound_proxies set revision = revision + 1 where id = $1")
        .bind(&stale.id)
        .execute(&db.pool)
        .await
        .unwrap();
    let [first_id, second_id, referenced_id, stale_id] =
        [&first, &second, &referenced, &stale].map(|proxy| proxy.id.clone());
    let (before, audits) = revision_and_audits(&db).await;
    let results = store
        .delete(vec![second, referenced, stale, first], &context())
        .await
        .unwrap();
    let [
        Completed(Ok(b)),
        Completed(Err(blocked)),
        Completed(Err(changed)),
        Completed(Ok(a)),
    ] = results.as_slice()
    else {
        panic!("结果应按输入顺序保留成功项与冲突项，实际为 {results:?}");
    };
    assert_eq!(blocked.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(blocked.resource(), PROXY_UPDATE_SOURCE);
    assert_eq!(changed.kind(), AdminStoreErrorKind::Conflict);
    assert_ne!(changed.resource(), PROXY_UPDATE_SOURCE);
    assert_eq!(a, b);
    let revision = i64::try_from(a.get()).unwrap();
    assert_eq!(revision, before + 1);
    assert_eq!(revision_and_audits(&db).await, (revision, audits + 4));

    let remaining: Vec<String> = sqlx::query_scalar("select id from outbound_proxies order by id")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(remaining, [referenced_id.clone(), stale_id.clone()]);
    let bindings: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "select id, outbound_proxy_id, outbound_proxy_url is not null
         from provider_accounts order by id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        bindings,
        [
            ("acct_a".into(), None, false),
            ("acct_b".into(), None, false),
            ("acct_referenced".into(), Some(referenced_id), true),
            ("acct_stale".into(), Some(stale_id), true),
        ]
    );
    let events: Vec<(String, String, String)> = sqlx::query_as(
        "select entity_kind, action, entity_ref from admin_audit_events
         where config_revision = $1 order by entity_ref",
    )
    .bind(revision)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        events,
        [
            ("provider_account".into(), "update".into(), "acct_a".into()),
            ("provider_account".into(), "update".into(), "acct_b".into()),
            ("outbound_proxy".into(), "delete".into(), first_id),
            ("outbound_proxy".into(), "delete".into(), second_id),
        ]
    );
    db.close().await;
}

#[tokio::test]
async fn proxy_deletion_audit_failure_rolls_back_the_entire_batch() {
    let Some(db) = TestDatabase::create("proxy_delete_rollback").await else {
        return;
    };
    let store = PgProxyRepository::new(db.pool.clone());
    let first = bound_proxy(&db, "a", 18080).await;
    let second = bound_proxy(&db, "b", 18081).await;
    let ids = [first.id.clone(), second.id.clone()];
    sqlx::query(
        "alter table admin_audit_events add constraint reject_second_delete
         check (not starts_with(entity_ref, 'proxy_b_')) not valid",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let before = revision_and_audits(&db).await;
    let error = store
        .delete(vec![first, second], &context())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Unavailable);
    assert_eq!(revision_and_audits(&db).await, before);
    for id in ids {
        assert_eq!(store.get(&id).await.unwrap().account_count, 1);
    }
    db.close().await;
}
