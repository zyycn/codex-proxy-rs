//! 内置排班草稿和批量保存遵守同一账号目录，混入插件账号不能部分发布

use super::{Fixture, TestDatabase, context};
use crate::postgres::provider_accounts::account;
use gateway_admin::{
    model::account_schedules::{
        ScheduleAction, ScheduleChange, ScheduleItem, ScheduleQuery, ScheduleScope, TargetChange,
        TargetKind,
    },
    ports::store::AdminStoreErrorKind,
};
use gateway_store::postgres::{PgProviderAccountRepository, ProviderAccountRepository};

#[tokio::test]
async fn schedule_save_and_preview_only_accept_builtin_accounts() {
    let Some((db, bundle)) = TestDatabase::with_bundle("plugin_schedules").await else {
        return;
    };
    let fixture = Fixture::install(db).await;
    let plugin = fixture.account("custom").await;
    let schedules = bundle.admin_ports().account_schedules();
    let query = || {
        serde_json::from_value::<ScheduleQuery>(serde_json::json!({
            "scope": "roster", "page": 1, "pageSize": 10, "summaryMinute": 0
        }))
        .unwrap()
    };
    let enroll = |id: &str| TargetChange {
        kind: TargetKind::Account,
        id: id.into(),
        action: ScheduleAction::Set(Vec::new()),
    };
    let mut picker = query();
    picker.scope = ScheduleScope::Account;
    let empty = schedules.query(&picker).await.unwrap();
    assert_eq!(empty.total, 0);
    assert!(empty.items.is_empty());

    let mut draft = query();
    draft.targets.push(enroll(&plugin.account_id));
    assert_eq!(
        schedules.query(&draft).await.unwrap_err().kind(),
        AdminStoreErrorKind::StaleRevision
    );
    assert_eq!(
        schedules
            .query(&query())
            .await
            .unwrap()
            .summary
            .unwrap()
            .pool_count,
        0
    );

    let builtin = "acct_native";
    PgProviderAccountRepository::new(fixture.db.pool.clone())
        .insert_provider_account(account(builtin, "native"))
        .await
        .unwrap();
    let page = schedules.query(&picker).await.unwrap();
    assert_eq!(page.total, 1);
    assert!(matches!(
        page.items.as_slice(),
        [ScheduleItem::Account { account, .. }] if account.id == builtin
    ));
    let revision = page.revision;
    let change = |targets| ScheduleChange {
        revision,
        clear: false,
        policy: None,
        targets,
    };
    let mixed = change(vec![enroll(builtin), enroll(&plugin.account_id)]);
    assert_eq!(
        schedules.save(mixed, &context()).await.unwrap_err().kind(),
        AdminStoreErrorKind::StaleRevision
    );
    let unchanged = schedules.query(&query()).await.unwrap();
    assert_eq!(unchanged.revision, revision);
    assert_eq!(unchanged.total, 0);
    assert_eq!(unchanged.summary.unwrap().available, 1);
    schedules
        .save(change(vec![enroll(builtin)]), &context())
        .await
        .unwrap();
    let saved = schedules.query(&query()).await.unwrap();
    assert_eq!(saved.total, 1);
    assert_eq!(saved.summary.unwrap().available, 0);
    drop(schedules);
    drop(bundle);
    fixture.db.close().await;
}
