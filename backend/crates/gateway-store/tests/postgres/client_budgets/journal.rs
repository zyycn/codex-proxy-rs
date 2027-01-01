//! 验证多实例结算可见性、未决请求恢复和准入版本保护

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use gateway_core::{
    engine::budget::ClientChargeJournal,
    lifecycle::CancellationToken,
    routing::ConfigRevision,
    task::{DaemonTask, WorkerDaemonContext},
};
use gateway_store::postgres::{BufferedClientBudgetStore, ClientBudgetWriter};

use super::*;

fn gateway(
    database: &TestDatabase,
    instance: &str,
) -> (BufferedClientBudgetStore, ClientBudgetWriter) {
    BufferedClientBudgetStore::new(
        PgClientBudgetStore::new(database.pool.clone()).with_cluster_instance(Some(instance)),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
}

async fn revision(database: &TestDatabase) -> ConfigRevision {
    let value: i64 =
        sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    ConfigRevision::new(value.try_into().unwrap()).unwrap()
}

async fn assert_no_pending_charges(database: &TestDatabase) {
    let pending: i64 = sqlx::query_scalar("select count(*) from client_api_key_pending_charges")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(pending, 0);
}

async fn register(
    store: &BufferedClientBudgetStore,
    charge: &ClientBudgetCharge,
    revision: ConfigRevision,
) -> Arc<dyn ClientChargeJournal> {
    store
        .register(charge.key_id.clone(), charge.request_id.clone(), revision)
        .await
        .unwrap()
        .journal
        .unwrap()
}

#[tokio::test]
async fn pricing_requirement_follows_key_limits_with_or_without_a_shared_journal() {
    let Some(database) = TestDatabase::create("budget_pricing").await else {
        return;
    };
    let local = PgClientBudgetStore::new(database.pool.clone());
    let (shared, _writer) = gateway(&database, "first");
    for (key, daily, weekly, required) in [
        ("daily", "1", "0", true),
        ("weekly", "0", "1", true),
        ("unlimited", "0", "0", false),
    ] {
        seed(&database, key, daily, weekly).await;
        let revision = revision(&database).await;
        let fee = charge(key, key, "0");
        let registration = local
            .register(key_id(key), fee.request_id.clone(), revision)
            .await
            .unwrap();
        assert!(registration.journal.is_none());
        assert_eq!(registration.requires_pricing, required);
        let registration = shared
            .register(key_id(key), fee.request_id.clone(), revision)
            .await
            .unwrap();
        assert!(registration.journal.is_some());
        assert_eq!(registration.requires_pricing, required);
        shared.settle(fee).await.unwrap();
    }
    database.close().await;
}

#[tokio::test]
async fn committed_cost_is_visible_across_gateways_without_running_the_writer() {
    let Some(database) = TestDatabase::create("cluster_charge").await else {
        return;
    };
    seed(&database, "key", "1.25", "0").await;
    let (first, _first_writer) = gateway(&database, "first");
    let (second, _second_writer) = gateway(&database, "second");
    let revision = revision(&database).await;
    let fee = charge("key", "settle", "1.25");
    let attempt = NonZeroU32::MIN;
    let journal = register(&first, &fee, revision).await;
    journal.begin_attempt(attempt).await.unwrap();
    journal
        .record_amount(attempt, fee.amount_usd)
        .await
        .unwrap();
    second.admit(key_id("key"), revision).await.unwrap();
    assert!(
        second
            .register(key_id("key"), fee.request_id.clone(), revision)
            .await
            .is_err()
    );
    first.settle(fee.clone()).await.unwrap();
    assert_eq!(
        second
            .admit(key_id("key"), revision)
            .await
            .unwrap_err()
            .client_error_code(),
        Some("key_daily_budget_exceeded")
    );
    // 提交后丢失确认，两端核对同一事件都无需等待 Key 锁
    let mut blocker = database.pool.begin().await.unwrap();
    sqlx::query("select 1 from client_api_keys where id = 'key' for update")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let (a, b) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(first.settle(fee.clone()), second.settle(fee))
    })
    .await
    .unwrap();
    blocker.rollback().await.unwrap();
    a.unwrap();
    b.unwrap();
    assert_eq!(
        status(&database, "key").await.weekly_used_usd.canonical(),
        "1.25"
    );
    assert!(journal.verify_revision().await.is_err());
    database.close().await;
}

#[tokio::test]
async fn terminal_cost_counts_once_across_retry_queue_and_database_commit() {
    let Some(database) = TestDatabase::create("cluster_charge_retry").await else {
        return;
    };
    seed(&database, "key", "2", "0").await;
    let (first, _first_writer) = gateway(&database, "first");
    let (second, _second_writer) = gateway(&database, "second");
    let revision = revision(&database).await;
    let fee = charge("key", "retry", "1.25");
    let _journal = register(&first, &fee, revision).await;
    sqlx::query(
        "alter table client_api_key_charge_events add constraint inject_failure
         check (request_id <> 'req_retry')",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    assert!(first.settle(fee.clone()).await.is_err());
    // 原节点同时持有数据库终结事实和内存重试项，两者代表同一次消费
    first.admit(key_id("key"), revision).await.unwrap();
    let additional = charge("key", "additional", "0.75");
    let _second_journal = register(&second, &additional, revision).await;
    second.settle(additional).await.unwrap();
    assert_eq!(
        status(&database, "key").await.daily_used_usd.canonical(),
        "0.75"
    );
    for store in [&first, &second] {
        assert_eq!(
            store
                .admit(key_id("key"), revision)
                .await
                .unwrap_err()
                .client_error_code(),
            Some("key_daily_budget_exceeded")
        );
        assert_eq!(
            store
                .register(
                    key_id("key"),
                    ModelRequestId::new("req_denied").unwrap(),
                    revision
                )
                .await
                .unwrap_err()
                .client_error_code(),
            Some("key_daily_budget_exceeded")
        );
    }
    sqlx::query("alter table client_api_key_charge_events drop constraint inject_failure")
        .execute(&database.pool)
        .await
        .unwrap();
    // 在线重试只能复用本机相同完成时间和金额的终结事实
    let other =
        PgClientBudgetStore::new(database.pool.clone()).with_cluster_instance(Some("second"));
    assert!(other.settle(fee.clone()).await.is_err());
    let original =
        PgClientBudgetStore::new(database.pool.clone()).with_cluster_instance(Some("first"));
    for mismatch in [
        ClientBudgetCharge {
            completed_at: SystemTime::UNIX_EPOCH,
            ..fee.clone()
        },
        ClientBudgetCharge {
            amount_usd: "1".parse().unwrap(),
            ..fee.clone()
        },
    ] {
        assert!(original.settle(mismatch).await.is_err());
    }
    // 已有终结行可以直接入账移除，任何重写都会触发约束
    sqlx::query(
        "alter table client_api_key_pending_charges add constraint prevent_rewrite
         check (request_id <> 'req_retry') not valid",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    first.settle(fee).await.unwrap();
    assert_eq!(
        status(&database, "key").await.daily_used_usd.canonical(),
        "2"
    );
    assert_no_pending_charges(&database).await;
    database.close().await;
}

#[tokio::test]
async fn registration_rechecks_unlimited_keys_without_claiming_denied_request_ids() {
    let Some(database) = TestDatabase::create("cluster_charge_recheck").await else {
        return;
    };
    seed(&database, "key", "0", "0").await;
    let (store, _writer) = gateway(&database, "first");
    let revision = revision(&database).await;
    let fee = charge("key", "queued", "0.1");
    store.admit(key_id("key"), revision).await.unwrap();
    let retry = || store.register(key_id("key"), fee.request_id.clone(), revision);
    for change in [
        "update client_api_keys set enabled = false where id = 'key'",
        "update client_api_keys set enabled = true, starts_at = now() - interval '2 days',
         expires_at = now() - interval '1 day' where id = 'key'",
    ] {
        sqlx::query(change).execute(&database.pool).await.unwrap();
        assert_eq!(
            retry().await.unwrap_err().kind(),
            GatewayErrorKind::PolicyDenied
        );
    }
    sqlx::raw_sql(
        "update client_api_keys set starts_at = null, expires_at = null where id = 'key';
         update client_api_key_budget_windows set daily_start = now() - interval '2 days',
            daily_end = now() - interval '1 day', daily_explicit = true where client_api_key_id = 'key'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    assert_eq!(
        retry().await.unwrap_err().client_error_code(),
        Some("key_budget_window_inactive")
    );
    PgAdminClientKeyStore::new(database.pool.clone())
        .reset_client_key_budget(
            ResetClientKeyBudget {
                id: key_id("key"),
                period: ClientKeyBudgetPeriod::Daily,
            },
            ClientKeyBudgetMutationOrigin::Admin,
            &context(),
        )
        .await
        .unwrap();
    let journal = register(&store, &fee, revision).await;
    journal.begin_attempt(NonZeroU32::MIN).await.unwrap();
    store.settle(fee.clone()).await.unwrap();
    assert!(retry().await.is_err());
    database.close().await;
}

#[tokio::test]
async fn retry_batch_confirms_already_posted_and_pending_costs_once() {
    let Some(database) = TestDatabase::create("cluster_charge_mixed_retry").await else {
        return;
    };
    seed(&database, "key", "2", "0").await;
    let (store, writer) = gateway(&database, "first");
    let revision = revision(&database).await;
    let first = charge("key", "posted", "0.75");
    let second = charge("key", "pending", "1.25");
    let _first = register(&store, &first, revision).await;
    let _second = register(&store, &second, revision).await;
    sqlx::query("alter table client_api_key_pending_charges add constraint inject_failure check (completed_at is null)")
        .execute(&database.pool)
        .await
        .unwrap();
    assert!(store.settle(first.clone()).await.is_err());
    assert!(store.settle(second).await.is_err());
    sqlx::query("alter table client_api_key_pending_charges drop constraint inject_failure")
        .execute(&database.pool)
        .await
        .unwrap();
    // 第一笔已入账但仍在重试队列中，第二笔只有本机终结事实
    store.settle(first.clone()).await.unwrap();
    assert_eq!(
        store
            .register(
                key_id("key"),
                ModelRequestId::new("req_denied").unwrap(),
                revision
            )
            .await
            .unwrap_err()
            .client_error_code(),
        Some("key_daily_budget_exceeded")
    );
    let stop = CancellationToken::new();
    stop.cancel();
    writer.run(WorkerDaemonContext::new(stop)).await.unwrap();
    assert_eq!(
        status(&database, "key").await.daily_used_usd.canonical(),
        "2"
    );
    assert_no_pending_charges(&database).await;
    let wrong_amount = ClientBudgetCharge {
        amount_usd: "1".parse().unwrap(),
        ..first
    };
    assert!(
        PgClientBudgetStore::new(database.pool.clone())
            .with_cluster_instance(Some("first"))
            .settle(wrong_amount)
            .await
            .is_err()
    );
    database.close().await;
}

#[tokio::test]
async fn failed_retry_preserves_the_previous_requests_completion() {
    let Some(database) = TestDatabase::create("cluster_charge_retry_failure").await else {
        return;
    };
    seed(&database, "key", "2", "0").await;
    let (store, writer) = gateway(&database, "first");
    let revision = revision(&database).await;
    let first = charge("key", "first", "0.75");
    let second = charge("key", "second", "1.25");
    let _first = register(&store, &first, revision).await;
    let _second = register(&store, &second, revision).await;
    sqlx::query("alter table client_api_key_pending_charges add constraint block_both check (completed_at is null)")
        .execute(&database.pool).await.unwrap();
    assert!(store.settle(first).await.is_err());
    assert!(store.settle(second).await.is_err());
    sqlx::query(
        "alter table client_api_key_pending_charges drop constraint block_both,
        add constraint block_second check (request_id <> 'req_second' or completed_at is null)",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    let stop = CancellationToken::new();
    stop.cancel();
    assert!(writer.run(WorkerDaemonContext::new(stop)).await.is_err());
    let completed: Vec<String> = sqlx::query_scalar(
        "select request_id from client_api_key_pending_charges
        where completed_at is not null and amount_usd = 0.75",
    )
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(completed, ["req_first"]);
    database.close().await;
}

#[tokio::test]
async fn stale_admission_cannot_open_or_advance_a_budget_window() {
    let Some(database) = TestDatabase::create("cluster_window_revision").await else {
        return;
    };
    seed(&database, "key", "0", "0").await;
    let (store, _writer) = gateway(&database, "first");
    let old = revision(&database).await;
    sqlx::query("update runtime_settings set config_revision = config_revision + 1 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    let current = revision(&database).await;
    let rejected = || store.admit(key_id("key"), old);
    assert_eq!(
        rejected().await.unwrap_err().kind(),
        GatewayErrorKind::RuntimeConfigurationUnavailable
    );
    assert!(
        store
            .register(
                key_id("key"),
                ModelRequestId::new("req_stale").unwrap(),
                old
            )
            .await
            .is_err()
    );
    let windows: i64 = sqlx::query_scalar(
        "select count(*) from client_api_key_budget_windows where client_api_key_id = 'key'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(windows, 0);
    assert_no_pending_charges(&database).await;
    assert_eq!(
        store.admit(key_id("key"), current).await.unwrap(),
        Some(current)
    );
    sqlx::query(
        "update client_api_key_budget_windows set weekly_start = now() - interval '8 days',
        weekly_end = now() - interval '1 day', weekly_used_usd = 1 where client_api_key_id = 'key'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    assert_eq!(
        rejected().await.unwrap_err().kind(),
        GatewayErrorKind::RuntimeConfigurationUnavailable
    );
    let unchanged: bool = sqlx::query_scalar(
        "select weekly_end < now() and weekly_used_usd = 1
        from client_api_key_budget_windows where client_api_key_id = 'key'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert!(unchanged);
    database.close().await;
}

#[tokio::test]
async fn queued_attempt_cannot_use_stale_capacity_when_notification_is_lost() {
    let Some(database) = TestDatabase::create("cluster_charge_revision").await else {
        return;
    };
    seed(&database, "key", "0", "0").await;
    let (first, _writer) = gateway(&database, "first");
    let old = revision(&database).await;
    let direct = PgClientBudgetStore::new(database.pool.clone());
    assert_eq!(direct.admit(key_id("key"), old).await.unwrap(), None);
    let direct = direct.with_cluster_instance(Some("second"));
    assert_eq!(direct.admit(key_id("key"), old).await.unwrap(), Some(old));
    assert_eq!(first.admit(key_id("key"), old).await.unwrap(), Some(old));
    let fee = charge("key", "old", "0.75");
    let journal = register(&first, &fee, old).await;
    journal.begin_attempt(NonZeroU32::MIN).await.unwrap();
    journal.verify_revision().await.unwrap();
    sqlx::query("update runtime_settings set config_revision = config_revision + 1 where id = 1")
        .execute(&database.pool)
        .await
        .unwrap();
    let current = revision(&database).await;
    assert_eq!(
        first.admit(key_id("key"), current).await.unwrap(),
        Some(current)
    );
    assert_eq!(
        direct.admit(key_id("key"), current).await.unwrap(),
        Some(current)
    );
    assert!(journal.verify_revision().await.is_err());
    assert!(
        journal
            .begin_attempt(NonZeroU32::new(2).unwrap())
            .await
            .is_err()
    );
    assert!(
        first
            .register(
                key_id("key"),
                ModelRequestId::new("req_stale").unwrap(),
                old
            )
            .await
            .is_err()
    );
    // 授权变化不能阻断已取得费用的写入和结算
    journal
        .record_amount(NonZeroU32::MIN, fee.amount_usd)
        .await
        .unwrap();
    first.settle(fee).await.unwrap();
    assert_eq!(
        status(&database, "key").await.daily_used_usd.canonical(),
        "0.75"
    );
    database.close().await;
}

async fn reconcile_once(writer: &ClientBudgetWriter) {
    let context = WorkerDaemonContext::new(CancellationToken::new());
    let worker = writer.recovery_worker().unwrap();
    let task = tokio::spawn({
        let context = context.clone();
        async move { worker.run(context).await }
    });
    tokio::time::timeout(Duration::from_secs(4), context.progress_since(0))
        .await
        .unwrap();
    context.cancellation().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn only_the_gateway_that_cancelled_registration_can_reclaim_its_late_insert() {
    let Some(database) = TestDatabase::create("late_registration").await else {
        return;
    };
    seed(&database, "free", "0", "0").await;
    seed(&database, "limited", "1", "0").await;
    let revision = revision(&database).await;
    let (local, writer) = gateway(&database, "local");
    let (_, other) = gateway(&database, "other");
    // 已交付的凭证即使尚无尝试，也不能按取消的登记回收
    drop(register(&local, &charge("free", "issued", "0"), revision).await);
    sqlx::raw_sql(
        "create function hold_registration() returns trigger language plpgsql as $$
         begin
             perform 1 from runtime_settings where id = 1 for update;
             return new;
         end $$;
         create trigger hold_registration after insert on client_api_key_pending_charges
         for each row execute function hold_registration()",
    )
    .execute(&database.pool)
    .await
    .unwrap();

    for key in ["free", "limited"] {
        local.admit(key_id(key), revision).await.unwrap();
        let mut blocker = database.pool.begin().await.unwrap();
        sqlx::query("select id from runtime_settings where id = 1 for update")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let request = charge(key, key, "0");
        let result = local
            .register(key_id(key), request.request_id, revision)
            .await;
        assert_eq!(
            result.unwrap_err().kind(),
            GatewayErrorKind::ProviderInfrastructureUnavailable
        );
        blocker.rollback().await.unwrap();
    }
    // 等数据库实际提交两条迟到的登记，再验证对账时的操作范围
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let rows: i64 =
                sqlx::query_scalar("select count(*) from client_api_key_pending_charges")
                    .fetch_one(&database.pool)
                    .await
                    .unwrap();
            if rows == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    reconcile_once(&other).await;
    let count: i64 = sqlx::query_scalar("select count(*) from client_api_key_pending_charges")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
    // 单条记录仍被锁住时，其他登记照常回收
    let mut blocker = database.pool.begin().await.unwrap();
    sqlx::query(
        "select request_id from client_api_key_pending_charges where request_id = 'req_limited' for update",
    )
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    reconcile_once(&writer).await;
    let pending: Vec<String> = sqlx::query_scalar(
        "select request_id from client_api_key_pending_charges order by request_id",
    )
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(pending, ["req_issued", "req_limited"]);
    blocker.rollback().await.unwrap();
    reconcile_once(&writer).await;
    let remaining: Vec<String> =
        sqlx::query_scalar("select request_id from client_api_key_pending_charges")
            .fetch_all(&database.pool)
            .await
            .unwrap();
    assert_eq!(remaining, ["req_issued"]);
    let events: i64 = sqlx::query_scalar("select count(*) from client_api_key_charge_events")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(events, 0);
    database.close().await;
}

#[tokio::test]
async fn renewal_only_extends_live_local_requests_and_allows_another_attempt() {
    let Some(database) = TestDatabase::create("charge_renewal").await else {
        return;
    };
    seed(&database, "key", "0", "0").await;
    let (local, writer) = gateway(&database, "local");
    let (other, _writer) = gateway(&database, "other");
    let revision = revision(&database).await;
    let fee = charge("key", "active", "0.25");
    let active = register(&local, &fee, revision).await;
    active.begin_attempt(NonZeroU32::MIN).await.unwrap();
    let _remote = register(&other, &charge("key", "remote", "0"), revision).await;
    drop(register(&local, &charge("key", "dropped", "0"), revision).await);
    let expired = register(&local, &charge("key", "expired", "0"), revision).await;
    // 缩短首个租期，用数据库时钟区分本轮续租和原始登记
    sqlx::query(
        "update client_api_key_pending_charges set lease_until = now() +
         case when request_id = 'req_expired' then interval '-1 second' else interval '8 seconds' end",
    )
    .execute(&database.pool)
    .await
    .unwrap();

    reconcile_once(&writer).await;
    let renewed: Vec<String> = sqlx::query_scalar(
        "select request_id from client_api_key_pending_charges where lease_until > now() + interval '8 seconds'",
    )
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(renewed, ["req_active"]);
    assert!(expired.verify_revision().await.is_err());
    active.verify_revision().await.unwrap();
    active
        .begin_attempt(NonZeroU32::new(2).unwrap())
        .await
        .unwrap();
    local.settle(fee).await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn lost_gateway_recovers_completed_charges_and_preserves_unknown_attempts() {
    let Some(database) = TestDatabase::create("cluster_charge_recover").await else {
        return;
    };
    seed(&database, "key", "2", "0").await;
    let (first, first_writer) = gateway(&database, "first");
    let old = revision(&database).await;
    let fee = charge("key", "known", "2.50");
    let partial = charge("key", "unknown", "0.5");
    let interrupted = register(&first, &partial, old).await;
    assert!(
        interrupted
            .record_amount(NonZeroU32::MIN, partial.amount_usd)
            .await
            .is_err()
    );
    interrupted.begin_attempt(NonZeroU32::MIN).await.unwrap();
    interrupted
        .record_amount(NonZeroU32::MIN, partial.amount_usd)
        .await
        .unwrap();
    assert!(interrupted.begin_attempt(NonZeroU32::MIN).await.is_err());
    interrupted
        .begin_attempt(NonZeroU32::new(2).unwrap())
        .await
        .unwrap();
    let known = register(&first, &fee, old).await;
    known.begin_attempt(NonZeroU32::MIN).await.unwrap();
    known
        .record_amount(NonZeroU32::MIN, fee.amount_usd)
        .await
        .unwrap();
    let mut blocker = database.pool.begin().await.unwrap();
    sqlx::query("select 1 from client_api_keys where id = 'key' for update")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let settling = tokio::spawn(async move { first.settle(fee).await });
    // 保证停在终结事实已提交、账本事务尚未取得 Key 锁的窗口
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if sqlx::query_scalar::<_, bool>(
                "select completed_at is not null from client_api_key_pending_charges
                 where request_id = 'req_known'",
            )
            .fetch_one(&mut *blocker)
            .await
            .unwrap()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    settling.abort();
    assert!(settling.await.unwrap_err().is_cancelled());
    drop((first_writer, interrupted, known));
    blocker.rollback().await.unwrap();
    // 原网关已经退出，下一次准入不能等到账本恢复任务完成才看到终结金额
    let (second, writer) = gateway(&database, "second");
    assert_eq!(
        second
            .admit(key_id("key"), old)
            .await
            .unwrap_err()
            .client_error_code(),
        Some("key_daily_budget_exceeded")
    );
    PgAdminClientKeyStore::new(database.pool.clone())
        .reset_client_key_budget(
            ResetClientKeyBudget {
                id: key_id("key"),
                period: ClientKeyBudgetPeriod::Daily,
            },
            ClientKeyBudgetMutationOrigin::Admin,
            &context(),
        )
        .await
        .unwrap();
    sqlx::query(
        "update client_api_key_pending_charges set lease_until = now() - interval '1 second'",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    // 同一笔待结算费用仍在周窗口，人工重置日窗口后不能在日窗口重复收取
    second.admit(key_id("key"), old).await.unwrap();
    let stop = CancellationToken::new();
    let context = WorkerDaemonContext::new(stop.clone());
    let recovery = writer.recovery_worker().unwrap();
    let worker = tokio::spawn(async move { recovery.run(context).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        while status(&database, "key").await.weekly_used_usd.canonical() == "0" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let amounts = status(&database, "key").await;
    assert_eq!(amounts.daily_used_usd.canonical(), "0");
    assert_eq!(amounts.weekly_used_usd.canonical(), "2.5");
    second.admit(key_id("key"), old).await.unwrap();
    stop.cancel();
    worker.await.unwrap().unwrap();
    drop(writer);
    assert!(second.admit(key_id("key"), old).await.is_err());
    let pending: Vec<(String, bool, Option<String>)> = sqlx::query_as(
        "select p.request_id, p.needs_review, trim_scale((a.value ->> 'amount_usd')::numeric)::text
         from client_api_key_pending_charges p cross join lateral jsonb_each(p.attempts) a
         where a.value ? 'observed_at' order by a.key::bigint",
    )
    .fetch_all(&database.pool)
    .await
    .unwrap();
    assert_eq!(
        pending,
        [
            ("req_unknown".into(), true, Some("0.5".into())),
            ("req_unknown".into(), true, None),
        ]
    );
    let events: Vec<String> =
        sqlx::query_scalar("select request_id from client_api_key_charge_events")
            .fetch_all(&database.pool)
            .await
            .unwrap();
    assert_eq!(events, ["req_known"]);
    database.close().await;
}

#[tokio::test]
async fn settlement_waiting_for_key_lock_uses_the_new_reset_boundary_and_totals() {
    let Some(database) = TestDatabase::create("charge_lock_reset").await else {
        return;
    };
    seed(&database, "key", "5", "10").await;
    let (gateway, _writer) = gateway(&database, "waiting");
    let fee = charge("key", "waiting", "1.25");
    let _journal = register(&gateway, &fee, revision(&database).await).await;
    let mut reset = database.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar(
        "select pg_backend_pid() from client_api_keys where id = 'key' for update",
    )
    .fetch_one(&mut *reset)
    .await
    .unwrap();
    let writing = tokio::spawn(async move { gateway.settle(fee).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists(select from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&database.admin)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // 结算语句已经开始，现在才改变日窗口边界和周累计
    sqlx::query(
        "update client_api_key_budget_windows
         set daily_start = clock_timestamp(), daily_used_usd = 0, weekly_used_usd = 3
         where client_api_key_id = 'key'",
    )
    .execute(&mut *reset)
    .await
    .unwrap();
    reset.commit().await.unwrap();
    writing.await.unwrap().unwrap();
    let amounts = status(&database, "key").await;
    assert_eq!(amounts.daily_used_usd.canonical(), "0");
    assert_eq!(amounts.weekly_used_usd.canonical(), "4.25");
    database.close().await;
}

#[tokio::test]
async fn concurrent_settlements_share_key_transactions_but_require_individual_confirmation() {
    let Some(database) = TestDatabase::create("cluster_charge_batch").await else {
        return;
    };
    seed(&database, "busy", "0.40", "0").await;
    seed(&database, "other", "0", "0").await;
    let (gateway, _writer) = gateway(&database, "first");
    let gateway = Arc::new(gateway);
    let revision = revision(&database).await;
    let mut charges = Vec::new();
    for i in 0..40 {
        let fee = charge("busy", &format!("batch_{i}"), "0.01");
        let _ = register(&gateway, &fee, revision).await;
        charges.push(fee);
    }
    let other = charge("other", "independent", "1");
    let _other = register(&gateway, &other, revision).await;

    // 单独连接占住 Key 锁，给同 Key 的请求留下持久化终结事实的机会
    let locks = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let mut blocker = locks.begin().await.unwrap();
    sqlx::query("select 1 from client_api_keys where id = 'busy' for update")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let mut writing = tokio::task::JoinSet::new();
    for fee in charges {
        let gateway = Arc::clone(&gateway);
        writing.spawn(async move { gateway.settle(fee).await });
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let count = sqlx::query_scalar::<_, i64>(
                "select count(*) from client_api_key_pending_charges where completed_at is not null",
            ).fetch_one(&mut *blocker).await.unwrap();
            if count == 40 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(gateway.admit(key_id("busy"), revision).await.unwrap_err().client_error_code(),
            Some("key_daily_budget_exceeded"));
        gateway.settle(other).await.unwrap();
        assert!(writing.try_join_next().is_none());
    }).await.unwrap();
    blocker.rollback().await.unwrap();
    locks.close().await;
    while let Some(result) = writing.join_next().await {
        result.unwrap().unwrap();
    }
    let (events, transactions): (i64, i64) = sqlx::query_as(
        "select count(*), count(distinct xmin::text) from client_api_key_charge_events
         where client_api_key_id = 'busy'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(events, 40);
    assert!((2..events).contains(&transactions));
    assert_eq!(
        status(&database, "busy").await.daily_used_usd.canonical(),
        "0.4"
    );
    assert_eq!(
        status(&database, "other").await.daily_used_usd.canonical(),
        "1"
    );
    assert_no_pending_charges(&database).await;
    database.close().await;
}

#[tokio::test]
async fn expired_charges_are_visible_before_recovery_and_committed_by_key() {
    let Some(database) = TestDatabase::create("cluster_charge_batch").await else {
        return;
    };
    seed(&database, "key", "2", "0").await;
    let (store, writer) = gateway(&database, "survivor");
    sqlx::query(
        "insert into client_api_key_pending_charges
            (request_id, client_api_key_id, instance_id, config_revision, lease_until, completed_at, amount_usd)
         select 'req_batch_' || id, 'key', 'lost', 1, now() - interval '1 second', now(), 0.125
         from generate_series(1, 16) id",
    ).execute(&database.pool).await.unwrap();
    // 尚未开窗时也按自然日累计，不能因本机没有重试条目而放行
    assert!(
        store
            .admit(key_id("key"), revision(&database).await)
            .await
            .is_err()
    );
    let stop = CancellationToken::new();
    let context = WorkerDaemonContext::new(stop.clone());
    let recovery = writer.recovery_worker().unwrap();
    let worker = tokio::spawn(async move { recovery.run(context).await });
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let (count, transactions): (i64,i64) = sqlx::query_as(
                "select count(*),count(distinct xmin::text) from client_api_key_charge_events where client_api_key_id = 'key'",
            ).fetch_one(&database.pool).await.unwrap();
            if count == 16 {
                assert_eq!(transactions, 1);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    stop.cancel();
    worker.await.unwrap().unwrap();
    let amounts = status(&database, "key").await;
    assert_eq!(amounts.daily_used_usd.canonical(), "2");
    assert_eq!(amounts.weekly_used_usd.canonical(), "2");
    assert!(
        store
            .admit(key_id("key"), revision(&database).await)
            .await
            .is_err()
    );
    database.close().await;
}
