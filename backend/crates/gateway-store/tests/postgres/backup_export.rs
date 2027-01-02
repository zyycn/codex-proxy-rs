//! 用实际 PostgreSQL 工具验收业务备份、恢复与恢复后的统计续算

use chrono::{TimeDelta, Utc};
use gateway_admin::ports::backup::{DatabaseDumpPort as _, DumpRequest};
use gateway_admin::{
    model::client_keys::{
        ClientKeyBudgetMutationOrigin, ClientKeyBudgetWindowPeriod, ExplicitClientKeyBudgetWindow,
        SetClientKeyBudgetWindow,
    },
    model::usage_data::{ProviderScope, UsageMetric},
    ports::store::{AdminStoreErrorKind, ClientKeyStore as _},
};
use gateway_core::engine::budget::ClientBudgetPort as _;
use gateway_core::lifecycle::CancellationToken;
use gateway_store::backup::{pg_dump::PgDumpAdapter, staging::StagingArea};
use gateway_store::postgres::{
    ObservabilityRange, PgAdminClientKeyStore, PgClientBudgetStore, UsageRecordFilter,
};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::client_budgets::{charge, context, key_id};
use super::{
    TestDatabase, analytics::seed, drain_analytics, observability_repository, usage_data::totals,
};

#[tokio::test]
async fn business_backup_restores_core_state_and_usage_without_request_history() {
    let Some(database) = TestDatabase::create("business_backup").await else {
        return;
    };
    let hour = "2026-10-15T12:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    for id in ["native_a", "native_b", "native_c"] {
        seed(&database.pool, id, hour + TimeDelta::minutes(5), &[]).await;
    }
    sqlx::raw_sql("insert into client_api_keys(id,name,key,weekly_limit_usd,created_at,updated_at) values('restore_key','restore key','sk_backup_test',9.5,now(),now());
        insert into client_api_key_budget_windows values('restore_key',now(),now()+interval '1 day',now(),now()+interval '7 days',2.5,9.5);
        insert into client_api_key_charge_events(request_id,client_api_key_id,amount_usd,completed_at) values('native_a','restore_key',2.5,now());
        insert into plugin_update_sources(plugin_id,source_json) values('backup.test','{}');
        insert into plugin_artifacts(sha256,plugin_id,metadata_json,source_json,archive,accepted_at) values(repeat('a',64),'backup.test','{\"version\":\"1.0.0\"}','{}',decode('010203','hex'),now());
        update runtime_settings set usage_retention_days=3;
        update model_requests set cost_source='provider_reported',cost_amount=0.5,cost_currency='USD';
        update model_requests set provider_kind='openai',provider_origin='builtin' where id='native_a';
        update model_requests set provider_kind='p-video',provider_origin='plugin',
            provider_instance_id='11111111-1111-4111-8111-111111111111',provider_operation='video.create'
            where id in ('native_b','native_c');
        update model_requests set requested_model_id='model_b',cached_input_tokens=30,reasoning_output_tokens=7
            where id='native_c';
        insert into request_analytics_1h(bucket_start,collection,dimensions,outcome,schema_version,histogram_version,counts,costs,distributions)
        values('2026-10-15T12:00:00Z','usage_contribution',array['p-other','model','','','','','maintained'],'',0,0,'{\"request_count\":7,\"total_tokens\":900}','{\"USD\":\"1.25\"}','{}')")
        .execute(&database.pool).await.unwrap();
    drain_analytics(&database.pool).await;
    let range = ObservabilityRange::new(hour, hour + TimeDelta::hours(1)).unwrap();
    let before = totals(&database.pool, range, ProviderScope::All).await;
    assert_eq!(before.values[&UsageMetric::RequestCount].get(), 10);
    assert_eq!(before.values[&UsageMetric::TotalTokens].get(), 1260);
    assert_eq!(before.costs[0].currency, "USD");
    assert_eq!(before.costs[0].amount, "2.75");
    let directory = tempfile::tempdir().unwrap();
    let staging =
        Arc::new(StagingArea::open(directory.path().to_owned(), 8 * 1024 * 1024).unwrap());
    let mut url = url::Url::parse(&std::env::var("CPR_TEST_DATABASE_URL").unwrap()).unwrap();
    let password = percent_encoding::percent_decode_str(url.password().unwrap_or_default())
        .decode_utf8()
        .unwrap()
        .into_owned();
    url.set_password(None).unwrap();
    // 固定复用同一条连接，验证备份结束后仍执行原会话的空闲保护
    let backup_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*database.pool.connect_options()).clone())
        .await
        .unwrap();
    let adapter = PgDumpAdapter::new(
        staging.clone(),
        url.to_string(),
        password.clone(),
        backup_pool.clone(),
        crate::postgres::observability_query_budget(),
    );
    sqlx::query("update request_analytics_build_state set backfill_complete=false")
        .execute(&database.pool)
        .await
        .unwrap();
    let error = adapter
        .dump(DumpRequest {
            staging_id: "rebuilding".to_owned(),
            backup_id: "rebuilding".to_owned(),
            cancellation: CancellationToken::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.code(),
        gateway_admin::model::backup::code::ANALYTICS_NOT_READY
    );
    assert!(!staging.partial_path("rebuilding").exists());
    sqlx::query("update request_analytics_build_state set backfill_complete=true")
        .execute(&database.pool)
        .await
        .unwrap();
    // 先从内置任务的暂存文件恢复，再由插件的一次性归档恢复新增用量
    for (first, expected_requests, expected_tokens) in [(true, 10, 1260), (false, 11, 1380)] {
        let reader: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if first {
            let session: (i32, String) = sqlx::query_as(
                "select pg_backend_pid(), set_config('idle_in_transaction_session_timeout','100ms',false)",
            )
            .fetch_one(&backup_pool)
            .await
            .unwrap();
            let mut blocker = database.pool.begin().await.unwrap();
            sqlx::query("lock table plugin_artifacts in access exclusive mode")
                .execute(&mut *blocker)
                .await
                .unwrap();
            let dump = adapter.dump(DumpRequest {
                staging_id: "first".to_owned(),
                backup_id: "first".to_owned(),
                cancellation: CancellationToken::new(),
            });
            let (artifact, ()) = tokio::join!(dump, delay_dump(blocker));
            let artifact = artifact.unwrap();
            let returned: (i32, String) = sqlx::query_as(
                "select pg_backend_pid(), current_setting('idle_in_transaction_session_timeout')",
            )
            .fetch_one(&backup_pool)
            .await
            .unwrap();
            assert_eq!(returned, session);
            Box::new(tokio::fs::File::open(artifact.path).await.unwrap())
        } else {
            let archive = adapter.export(CancellationToken::new()).await.unwrap();
            assert!(!staging.final_path(&archive.backup_id).exists());
            archive.reader
        };
        let file = tokio::io::BufReader::new(reader);
        let mut sql = Vec::new();
        async_compression::tokio::bufread::GzipDecoder::new(file)
            .read_to_end(&mut sql)
            .await
            .unwrap();
        let schema: String = sqlx::query_scalar("select current_schema()")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        // 仅清空本测试随机 schema，模拟新库预先存在 public 的状态
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "drop schema \"{schema}\" cascade; create schema \"{schema}\""
        )))
        .execute(&database.pool)
        .await
        .unwrap();
        let mut process = tokio::process::Command::new("psql")
            .args([
                "-X",
                "--single-transaction",
                "--set=ON_ERROR_STOP=1",
                "--dbname",
                url.as_str(),
            ])
            .env("PGPASSWORD", &password)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("PostgreSQL 18 psql must be in PATH");
        process.stdin.take().unwrap().write_all(&sql).await.unwrap();
        let output = process.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let retained: (i64,i64,i64) = sqlx::query_as("select (select count(*) from model_requests),(select count(*) from request_analytics_facts),(select count(*) from client_api_key_charge_events)")
            .fetch_one(&database.pool).await.unwrap();
        assert_eq!(retained, (0, 0, 0));
        let budget: (String,String) = sqlx::query_as("select daily_used_usd::text,weekly_used_usd::text from client_api_key_budget_windows where client_api_key_id='restore_key'")
            .fetch_one(&database.pool).await.unwrap();
        assert_eq!(
            budget,
            ("2.5000000000".to_owned(), "9.5000000000".to_owned())
        );
        let keys = PgAdminClientKeyStore::new(database.pool.clone());
        let ledger = PgClientBudgetStore::new(database.pool.clone());
        let revision = gateway_core::routing::ConfigRevision::new(1).unwrap();
        let key = key_id("restore_key");
        let saved = keys
            .client_key_budget_window(&key, ClientKeyBudgetWindowPeriod::Weekly)
            .await
            .unwrap();
        let mut change = SetClientKeyBudgetWindow {
            id: key.clone(),
            period: ClientKeyBudgetWindowPeriod::Weekly,
            expected_revision: saved.revision,
            window: Some(ExplicitClientKeyBudgetWindow {
                resume_calendar: false,
                starts_at: saved.starts_at.unwrap(),
                ends_at: saved.ends_at.unwrap(),
            }),
        };
        let actor = ClientKeyBudgetMutationOrigin::Admin;
        change.expected_revision = keys
            .set_client_key_budget_window(change.clone(), actor.clone(), &context())
            .await
            .unwrap();
        change.window.as_mut().unwrap().ends_at += TimeDelta::microseconds(1);
        let conflict = keys
            .set_client_key_budget_window(change.clone(), actor.clone(), &context())
            .await
            .unwrap_err();
        assert_eq!(conflict.kind(), AdminStoreErrorKind::Conflict);
        assert_eq!(
            ledger
                .admit(key.clone(), revision)
                .await
                .unwrap_err()
                .client_error_code(),
            Some("key_weekly_budget_exceeded")
        );
        if !first {
            let start = Utc::now();
            ledger
                .settle(charge("restore_key", "new_cycle", "3"))
                .await
                .unwrap();
            change.window = Some(ExplicitClientKeyBudgetWindow {
                resume_calendar: false,
                starts_at: start,
                ends_at: start + TimeDelta::hours(1),
            });
            keys.set_client_key_budget_window(change, actor, &context())
                .await
                .unwrap();
            assert_eq!(
                keys.client_key_budget_window(&key, ClientKeyBudgetWindowPeriod::Weekly)
                    .await
                    .unwrap()
                    .used_usd
                    .canonical(),
                "3"
            );
            ledger.admit(key, revision).await.unwrap();
        }
        let archive: Vec<u8> = sqlx::query_scalar(
            "select archive from plugin_artifacts where plugin_id='backup.test'",
        )
        .fetch_one(&database.pool)
        .await
        .unwrap();
        assert_eq!(archive, [1, 2, 3]);
        let retention_days: i64 =
            sqlx::query_scalar("select usage_retention_days from runtime_settings")
                .fetch_one(&database.pool)
                .await
                .unwrap();
        assert_eq!(retention_days, 3);
        drain_analytics(&database.pool).await;
        let restored = totals(&database.pool, range, ProviderScope::All).await;
        assert_eq!(
            restored.values[&UsageMetric::RequestCount].get(),
            expected_requests
        );
        assert_eq!(
            restored.values[&UsageMetric::TotalTokens].get(),
            expected_tokens
        );
        assert_eq!(restored.costs.len(), 1);
        assert_eq!(restored.costs[0].currency, before.costs[0].currency);
        assert_eq!(restored.costs[0].amount, before.costs[0].amount);
        // 再次归档仍保留未选平台请求与插件用量，原生统计只计入明确归属的内置请求。
        let builtin = observability_repository(&database.pool)
            .usage_summary(range, UsageRecordFilter::default())
            .await
            .unwrap();
        assert_eq!(builtin.requests.request_count, 1);
        assert_eq!(builtin.requests.total_tokens, 120);
        assert_eq!(builtin.attempts.costs[0].amount.as_str(), "0.5");
        for (provider, requests, cost) in [("openai", 1, "0.5"), ("p-video", 2, "1")] {
            let by_platform = totals(
                &database.pool,
                range,
                ProviderScope::Provider(provider.into()),
            )
            .await;
            let counts = by_platform.values;
            assert_eq!(
                counts[&UsageMetric::RequestCount].get(),
                requests,
                "{provider}"
            );
            assert_eq!(
                counts[&UsageMetric::SuccessCount].get(),
                requests,
                "{provider}"
            );
            assert_eq!(counts[&UsageMetric::InputTokens].get(), 100 * requests);
            assert_eq!(counts[&UsageMetric::OutputTokens].get(), 20 * requests);
            assert_eq!(by_platform.costs[0].amount, cost);
            if provider == "p-video" {
                assert_eq!(counts[&UsageMetric::CachedInputTokens].get(), 30);
                assert_eq!(counts[&UsageMetric::ReasoningOutputTokens].get(), 7);
            }
        }
        if first {
            seed(
                &database.pool,
                "after_restore",
                hour + TimeDelta::minutes(10),
                &[],
            )
            .await;
            sqlx::query("update model_requests set provider_kind=null where id='after_restore'")
                .execute(&database.pool)
                .await
                .unwrap();
            drain_analytics(&database.pool).await;
        }
    }
    backup_pool.close().await;
    database.close().await;
}

// 从 pg_dump 确实开始等锁时计时，让快照连接空闲超过会话上限
async fn delay_dump(mut blocker: sqlx::Transaction<'_, sqlx::Postgres>) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from pg_locks where relation='plugin_artifacts'::regclass
             and not granted and waitstart < clock_timestamp() - interval '200 milliseconds')",
        )
        .fetch_one(&mut *blocker)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pg_dump must wait for the locked table");
    blocker.rollback().await.unwrap();
}
