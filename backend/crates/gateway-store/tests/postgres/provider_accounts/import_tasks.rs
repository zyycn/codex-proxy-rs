//! 导入成功必须和凭据写入一起提交，旧执行者不能跨代次覆盖

use super::*;
use gateway_admin::{
    model::{
        AdminError,
        import_tasks::{ImportItemStatus, ImportTaskClaim, ImportTaskItem},
        problem::AccountError,
        provider_credentials::{CredentialImportCommit, PreparedCredentialImport},
    },
    ports::import_tasks::{ImportTaskRecord, ImportTaskScope, ImportTaskStore},
};
use gateway_store::postgres::PgImportTaskStore;

#[tokio::test]
async fn import_tasks_fence_account_writes_and_commit_item_results_atomically() {
    let Some(db) = TestDatabase::create("import_tasks").await else {
        return;
    };
    let origin = PgImportTaskStore(db.pool.clone());
    let reader = PgImportTaskStore(db.pool.clone());
    let store = admin_account_store(&db.pool);
    let task_id = uuid::Uuid::now_v7();
    let submission = uuid::Uuid::now_v7();
    let actor = MutationActor::System;
    let context = MutationContext {
        actor: actor.clone(),
        request_id: "test-import".into(),
    };
    let provider = ProviderKind::new("openai").unwrap();
    let problem = AdminError::from(AccountError::ImportLimitExceeded { limit: 200 }).into_problem();
    origin
        .transact(ImportTaskScope::Active, &mut |tasks, now| {
            assert!(tasks.is_empty());
            tasks.push(ImportTaskRecord {
                task_id,
                submission_id: submission,
                fingerprint: [17; 32],
                actor: actor.clone(),
                lease_owner: "owner".into(),
                generation: 2,
                lease_until: now + TimeDelta::seconds(90),
                created_at: now,
                finished_at: None,
                stop_requested: false,
                items: (1..=2)
                    .map(|index| ImportTaskItem {
                        index,
                        provider: provider.clone(),
                        status: ImportItemStatus::Running,
                        account_ids: vec![],
                        problem: None,
                    })
                    .chain([ImportTaskItem {
                        index: 3,
                        provider: provider.clone(),
                        status: ImportItemStatus::Failed,
                        account_ids: vec![],
                        problem: Some(problem.clone()),
                    }])
                    .collect(),
            });
            Ok(())
        })
        .await
        .unwrap();
    let command = |id: &str, generation, index| CredentialImportCommit {
        task: Some(ImportTaskClaim {
            task_id,
            index,
            owner: "owner".into(),
            generation,
        }),
        prepared: PreparedCredentialImport {
            provider_kind: provider.clone(),
            credentials: vec![admin_adapter::credential(id, id)],
        },
        settings: None,
        outbound_proxy: None,
    };
    let repo = PgProviderAccountRepository::new(db.pool.clone());
    assert!(
        store
            .commit_credential_import(command("acct_stale", 1, 0), &context)
            .await
            .is_err()
    );
    assert!(
        repo.load_provider_account("acct_stale")
            .await
            .unwrap()
            .is_none()
    );
    let current = store
        .commit_credential_import(command("acct_current", 2, 0), &context)
        .await
        .unwrap();
    reader
        .transact(ImportTaskScope::Task(task_id), &mut |tasks, _| {
            assert_eq!(tasks[0].items[0].status, ImportItemStatus::Succeeded);
            assert_eq!(tasks[0].items[0].account_ids, current.credential_ids);
            assert!(tasks[0].finished_at.is_none());
            tasks[0].stop_requested = true;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        store
            .commit_credential_import(command("acct_replay", 2, 0), &context)
            .await
            .is_err()
    );
    assert!(
        repo.load_provider_account("acct_replay")
            .await
            .unwrap()
            .is_none()
    );
    store
        .commit_credential_import(command("acct_final", 2, 1), &context)
        .await
        .unwrap();
    reader
        .transact(ImportTaskScope::Retained, &mut |tasks, _| {
            assert!(tasks[0].finished_at.is_some());
            assert!(tasks[0].stop_requested);
            assert_eq!(tasks[0].items[2].problem.as_ref(), Some(&problem));
            assert!(
                tasks[0].items[..2]
                    .iter()
                    .all(|item| item.status == ImportItemStatus::Succeeded)
            );
            Ok(())
        })
        .await
        .unwrap();
    db.close().await;
}
