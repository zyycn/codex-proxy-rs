//! 账号资源键幂等，管理事实与凭据按提交结果同步生效

use super::{Fixture, context, create_account};
use crate::postgres::provider_accounts::account;
use gateway_admin::{
    model::{
        PageSize,
        plugin_provider::ProviderCredentialRequest,
        proxies::{NewProxy, ProxyAccountListQuery, ProxyListQuery, UpdateProxy},
    },
    ports::{
        plugin_resources::PluginResourceStore,
        plugins::PluginStore,
        proxy::ProxyStore,
        store::{AdminStoreErrorKind, PLUGIN_ACCOUNT_REFERENCE},
    },
};
use gateway_core::account::OutboundProxy;
use gateway_store::postgres::{
    PgProviderAccountRepository, PgProxyRepository, ProviderAccountRepository,
};
use secrecy::ExposeSecret as _;

#[tokio::test]
async fn unchanged_management_facts_preserve_the_credential_and_revision() {
    let Some(f) = Fixture::new("provider_account").await else {
        return;
    };
    let store = &f.store;
    let owner = &f.owner;
    assert!(
        store
            .list_provider_accounts(owner)
            .await
            .unwrap()
            .is_empty()
    );
    let first = f.account("one").await;
    let read = || ProviderCredentialRequest {
        account_id: first.account_id.clone(),
        credential_revision: first.credential_revision,
    };
    let initial = store.provider_credential(owner, read()).await.unwrap();
    let duplicate = store
        .save_provider_account(owner, create_account("one"), &context())
        .await
        .unwrap();
    assert_eq!(duplicate.value, first);
    assert!(duplicate.revision.is_none());
    let mut unchanged = create_account("one");
    unchanged.expected_revision = Some(first.revision);
    unchanged.credential = None;
    let saved = store
        .save_provider_account(owner, unchanged, &context())
        .await
        .unwrap();
    assert!(saved.revision.is_none());
    assert_eq!(saved.value, first);

    let mut edit = create_account("one");
    edit.expected_revision = Some(first.revision);
    edit.credential = None;
    edit.max_concurrency = 3;
    let edited = store
        .save_provider_account(owner, edit, &context())
        .await
        .unwrap()
        .value;
    assert_eq!(edited.max_concurrency, 3);
    assert!(edited.revision > first.revision);
    assert_eq!(edited.credential_revision, first.credential_revision);
    let after = store.provider_credential(owner, read()).await.unwrap();
    assert!(after.expose_secret() == initial.expose_secret());

    let revision = store.load_instances().await.unwrap().config_revision;
    for malformed in [Some("broken"), Some("[]"), None] {
        let mut invalid = create_account("one");
        invalid.expected_revision = Some(edited.revision);
        invalid.name = "discarded".into();
        invalid.authentication_kind = "other".into();
        invalid.credential = malformed.map(Into::into);
        assert!(
            store
                .save_provider_account(owner, invalid, &context())
                .await
                .is_err()
        );
    }
    assert_eq!(
        store.load_instances().await.unwrap().config_revision,
        revision
    );
    assert_eq!(store.list_provider_accounts(owner).await.unwrap(), [edited]);
    assert!(
        store
            .provider_credential(owner, read())
            .await
            .unwrap()
            .expose_secret()
            == initial.expose_secret()
    );
    f.db.close().await;
}

#[tokio::test]
async fn proxy_management_counts_builtin_accounts_and_preserves_plugin_bindings() {
    let Some(f) = Fixture::new("provider_proxy").await else {
        return;
    };
    let proxies = PgProxyRepository::new(f.db.pool.clone());
    let proxy = proxies
        .create(
            NewProxy {
                name: "shared".into(),
                proxy: OutboundProxy::parse("http://127.0.0.1:18080").unwrap(),
                auto_location: false,
                location: None,
                test: None,
            },
            &context(),
        )
        .await
        .unwrap()
        .record;
    let mut command = create_account("plugin");
    command.proxy_id = Some(proxy.id.clone());
    let bound = f
        .store
        .save_provider_account(&f.owner, command, &context())
        .await
        .unwrap()
        .value;
    let accounts = || {
        proxies.list_accounts(ProxyAccountListQuery {
            proxy_id: proxy.id.clone(),
            page: 1,
            page_size: PageSize::new(20).unwrap(),
            search: String::new(),
        })
    };
    let list = proxies
        .list(ProxyListQuery {
            page: 1,
            page_size: PageSize::new(20).unwrap(),
            search: proxy.name.clone(),
        })
        .await
        .unwrap();
    assert_eq!(list.items[0].account_count, 0);
    assert_eq!(accounts().await.unwrap().total, 0);

    let mut builtin = account("acct_builtin", "builtin");
    builtin.outbound_proxy = Some(proxy.proxy.clone());
    PgProviderAccountRepository::new(f.db.pool.clone())
        .insert_provider_account(builtin)
        .await
        .unwrap();
    let edited = proxies
        .update(
            UpdateProxy {
                block_fallback_when_disabled: None,
                id: proxy.id.clone(),
                revision: proxy.revision,
                name: proxy.name,
                proxy: Some(OutboundProxy::parse("http://127.0.0.1:18081").unwrap()),
                enabled: None,
                auto_location: None,
                location: None,
                max_websocket_connections: None,
                test: None,
            },
            &context(),
        )
        .await
        .unwrap()
        .record;
    assert_eq!(edited.account_count, 1);
    let unchanged = f.store.load_instances().await.unwrap().config_revision;
    let stale = proxies
        .delete(&proxy.id, proxy.revision, &context())
        .await
        .unwrap_err();
    assert_eq!(stale.kind(), AdminStoreErrorKind::Conflict);
    assert_ne!(stale.resource(), PLUGIN_ACCOUNT_REFERENCE);
    let blocked = proxies
        .delete(&proxy.id, edited.revision, &context())
        .await
        .unwrap_err();
    assert_eq!(blocked.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(blocked.resource(), PLUGIN_ACCOUNT_REFERENCE);
    assert_eq!(
        f.store.load_instances().await.unwrap().config_revision,
        unchanged
    );
    let visible = accounts().await.unwrap();
    assert_eq!(visible.total, 1);
    assert_eq!(visible.items[0].id, "acct_builtin");
    let id_only: bool = sqlx::query_scalar(
        "select outbound_proxy_id=$2 and outbound_proxy_url is null from provider_accounts where id=$1"
    ).bind(&bound.account_id).bind(&proxy.id).fetch_one(&f.db.pool).await.unwrap();
    assert!(id_only);

    let mut detach = create_account("plugin");
    detach.credential = None;
    detach.expected_revision = Some(bound.revision);
    f.store
        .save_provider_account(&f.owner, detach, &context())
        .await
        .unwrap();
    proxies
        .delete(&proxy.id, edited.revision, &context())
        .await
        .unwrap();
    f.db.close().await;
}

#[tokio::test]
async fn historical_builtin_usage_does_not_inherit_a_plugin_account_icon() {
    use crate::postgres::{analytics::seed, drain_analytics, observability_repository};
    use chrono::{TimeDelta, Utc};
    use gateway_admin::model::observability::UsageRecordStatus;
    use gateway_store::postgres::{
        DiagnosticDimension, ObservabilityPageSize, ObservabilityRange, UsageRecordQuery,
    };

    let Some(f) = Fixture::new("historical_account_icon").await else {
        return;
    };
    let account = f.account("remote").await;
    let pool = &f.db.pool;
    let start = Utc::now();
    seed(pool, "historical", start, &[]).await;
    // 旧请求或导入记录可能持有与现插件账号相同的引用
    let changed = sqlx::query("update provider_accounts set platform_icon='remote' where id=$1")
        .bind(&account.account_id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    sqlx::query("update model_requests set provider_account_ref=$1 where id='historical'")
        .bind(&account.account_id)
        .execute(pool)
        .await
        .unwrap();
    drain_analytics(pool).await;
    let repo = observability_repository(pool);
    let range =
        ObservabilityRange::new(start - TimeDelta::minutes(1), start + TimeDelta::minutes(2))
            .unwrap();
    let page = repo
        .list_usage_records(UsageRecordQuery {
            range,
            filter: Default::default(),
            current_page: 1,
            page_size: ObservabilityPageSize::new(1).unwrap(),
            status: UsageRecordStatus::All,
        })
        .await
        .unwrap();
    assert_eq!(page.items[0].id, "historical");
    assert!(page.items[0].platform_icon.is_none());
    let accounts = repo
        .usage_diagnostics(range, Default::default(), DiagnosticDimension::Account, 1)
        .await
        .unwrap();
    assert_eq!(accounts.items[0].key, account.account_id);
    assert!(accounts.items[0].platform_icon.is_none());
    f.db.close().await;
}
