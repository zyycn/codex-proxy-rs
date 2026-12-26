//! `PgBackupRepository` 的真实 PostgreSQL 集成测试

use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use gateway_admin::model::backup::{
    BackupBackend, BackupRecordSeed, BackupSettings, BackupStatus, BackupStatusTransition,
    BackupStorageBackend, UpdateBackupScheduleCommand, UpdateBackupStorageCommand,
};
use gateway_admin::model::{MutationActor, MutationContext};
use gateway_admin::ports::backup::{BackupRepository, StatusTransitionUpdate};
use gateway_admin::ports::store::AdminStoreErrorKind;
use gateway_store::postgres::PgBackupRepository;

use super::TestDatabase;

fn seed(
    storage_revision: u64,
    hex_suffix: &str,
    scheduled_at: Option<chrono::DateTime<Utc>>,
) -> BackupRecordSeed {
    let id = format!("backup_{hex_suffix}");
    BackupRecordSeed {
        storage_revision,
        created_at: Utc::now(),
        id: id.clone(),
        scheduled_at,
        object_key: format!("codex/2026/08/01/{id}.dump"),
        expires_at: None,
    }
}

fn context() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "store-test".to_owned(),
    }
}

fn transition(from: BackupStatus, to: BackupStatus) -> BackupStatusTransition {
    BackupStatusTransition::try_new(from, to).expect("legal backup status transition")
}

fn storage_command(endpoint: &str, storage_revision: u64) -> UpdateBackupStorageCommand {
    s3_command(endpoint, storage_revision, "ak", Some("sk-value"))
}

fn s3_command(
    endpoint: &str,
    storage_revision: u64,
    access_key_id: &str,
    secret: Option<&str>,
) -> UpdateBackupStorageCommand {
    UpdateBackupStorageCommand {
        storage_revision,
        bucket: "backup-bucket".to_owned(),
        prefix: "codex".to_owned(),
        backend: BackupBackend::S3 {
            endpoint: endpoint.to_owned(),
            region: "auto".to_owned(),
            access_key_id: access_key_id.to_owned(),
            secret_access_key: secret.map(SecretString::from),
            force_path_style: true,
        },
    }
}

fn gcs_command(storage_revision: u64) -> UpdateBackupStorageCommand {
    UpdateBackupStorageCommand {
        storage_revision,
        bucket: "backup-bucket".to_owned(),
        prefix: String::new(),
        backend: BackupBackend::Gcs,
    }
}

async fn enable_verified_schedule(repository: &PgBackupRepository) -> BackupSettings {
    let (settings, _) = repository
        .update_storage_settings(storage_command("https://one.example.com", 1), &context())
        .await
        .expect("configure storage");
    verify_and_enable(repository, settings.storage_revision).await
}

async fn verify_and_enable(
    repository: &PgBackupRepository,
    storage_revision: u64,
) -> BackupSettings {
    repository
        .record_verification(storage_revision, Utc::now())
        .await
        .expect("verify storage");
    repository
        .update_schedule_settings(
            UpdateBackupScheduleCommand {
                storage_revision,
                schedule_enabled: true,
                cron_expression: "0 2 * * *".to_owned(),

                retention_days: 7,
                retention_count: 5,
            },
            Some(Utc::now() + chrono::Duration::hours(1)),
            &context(),
            Default::default(),
        )
        .await
        .expect("enable schedule")
}

#[tokio::test]
async fn scheduled_completed_pages_keep_stable_order_and_exclude_other_records() {
    let Some(db) = TestDatabase::create("backup_retention_pages").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let now = Utc::now();
    sqlx::query(
        "insert into backup_records (
            id, trigger_kind, status, scheduled_at, object_key, size_bytes, sha256,
            error_code, error_message, started_at, completed_at, created_at, updated_at
         )
         select 'backup_' || lpad(to_hex(n), 32, '0'),
                case when n = 1006 then 'manual' else 'scheduled' end,
                case when n = 1007 then 'failed' else 'completed' end,
                case when n = 1006 then null else $1 - n * interval '1 minute' end,
                'codex/' || n || '.dump', 1, repeat('a', 64),
                case when n = 1007 then 'backup.pg_dump_failed' end,
                case when n = 1007 then '导出失败' end,
                $1 - interval '2 days', $1, $1 - interval '2 days', $1
           from generate_series(1, 1007) as n",
    )
    .bind(now)
    .execute(&db.pool)
    .await
    .expect("seed completed backups with tied completion times");

    let first = repository
        .list_scheduled_completed_desc(0, 1000)
        .await
        .expect("first page");
    let second = repository
        .list_scheduled_completed_desc(1000, 1000)
        .await
        .expect("second page");
    assert_eq!(first.len(), 1000);
    assert_eq!(second.len(), 5);
    let ids: Vec<_> = first
        .iter()
        .chain(&second)
        .map(|record| record.id.clone())
        .collect();
    let expected: Vec<_> = (1..=1005)
        .rev()
        .map(|index| format!("backup_{index:032x}"))
        .collect();
    assert_eq!(ids, expected);
    assert!(
        repository
            .list_scheduled_completed_desc(1005, 1000)
            .await
            .expect("past final page")
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn storage_rotation_pauses_schedule_and_rejects_stale_verification() {
    let Some(db) = TestDatabase::create("backup_rotation").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let before = enable_verified_schedule(&repository).await;
    let command = s3_command(
        "https://one.example.com",
        before.storage_revision,
        "ak",
        Some("rotated-secret"),
    );
    let (after, _) = repository
        .update_storage_settings(command, &context())
        .await
        .expect("rotate credentials while schedule is enabled");
    assert_eq!(after.storage_revision, before.storage_revision + 1);
    assert!(!after.schedule_enabled);
    assert!(after.next_run_at.is_none());
    assert!(after.last_verified_at.is_none());
    assert_eq!(after.cron_expression, before.cron_expression);
    let stale = seed(before.storage_revision, &"e".repeat(32), None);
    assert_eq!(
        repository
            .insert_backup_record(stale, &context())
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::StaleRevision
    );
    assert!(
        !repository
            .record_verification(before.storage_revision, Utc::now())
            .await
            .expect("stale verification is ignored")
    );
    let stale_save = s3_command(
        "https://one.example.com",
        before.storage_revision,
        "ak",
        None,
    );
    assert_eq!(
        repository
            .update_storage_settings(stale_save, &context())
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::StaleRevision,
    );
    let mut enable = UpdateBackupScheduleCommand {
        storage_revision: before.storage_revision,
        schedule_enabled: true,
        cron_expression: "0 2 * * *".into(),
        retention_days: 7,
        retention_count: 5,
    };
    for expected in [
        AdminStoreErrorKind::StaleRevision,
        AdminStoreErrorKind::Conflict,
    ] {
        let failure = repository
            .update_schedule_settings(
                enable.clone(),
                Some(Utc::now()),
                &context(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(failure.kind(), expected);
        enable.storage_revision = after.storage_revision;
    }
    let changed: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events
         where action = 'backup.s3_config_updated' and 'schedule_enabled' = any(changed_fields)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("schedule pause is audited with storage change");
    for field in [
        "secret_access_key",
        "schedule_enabled",
        "next_run_at",
        "last_verified_at",
    ] {
        assert!(
            changed.iter().any(|value| value == field),
            "missing audited field {field}"
        );
    }
    db.close().await;
}

#[tokio::test]
async fn unchanged_storage_preserves_verification_schedule_and_revision() {
    let Some(db) = TestDatabase::create("backup_noop_save").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let before = enable_verified_schedule(&repository).await;
    let revision: i64 = sqlx::query_scalar("select config_revision from runtime_settings")
        .fetch_one(&db.pool)
        .await
        .expect("current config revision");
    let audit_count: i64 = sqlx::query_scalar("select count(*) from admin_audit_events")
        .fetch_one(&db.pool)
        .await
        .expect("current audit count");
    for secret in [Some("sk-value"), None] {
        let command = s3_command(
            "https://one.example.com",
            before.storage_revision,
            "ak",
            secret,
        );
        let (after, config_revision) = repository
            .update_storage_settings(command, &context())
            .await
            .expect("save unchanged storage");
        assert_eq!(after.storage_revision, before.storage_revision);
        assert_eq!(after.last_verified_at, before.last_verified_at);
        assert_eq!(after.next_run_at, before.next_run_at);
        assert!(after.schedule_enabled);
        assert_eq!(config_revision.get(), u64::try_from(revision).unwrap());
    }
    let current_count: i64 = sqlx::query_scalar("select count(*) from admin_audit_events")
        .fetch_one(&db.pool)
        .await
        .expect("read audit count after no-op");
    assert_eq!(current_count, audit_count);
    db.close().await;
}

#[tokio::test]
async fn switching_to_gcs_clears_s3_credentials_and_requires_fresh_verification() {
    let Some(db) = TestDatabase::create("backup_gcs_switch").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let before = enable_verified_schedule(&repository).await;
    let (gcs, _) = repository
        .update_storage_settings(gcs_command(before.storage_revision), &context())
        .await
        .expect("switch from S3 to GCS");
    assert_eq!(gcs.storage_backend, BackupStorageBackend::Gcs);
    assert_eq!(gcs.storage_revision, before.storage_revision + 1);
    assert_eq!(gcs.prefix.as_deref(), Some(""));
    assert!(gcs.storage_configured());
    assert!(gcs.endpoint.is_none() && gcs.region.is_none());
    assert!(gcs.access_key_id.is_none() && gcs.secret_access_key.is_none());
    assert!(!gcs.force_path_style);
    assert!(!gcs.storage_verified() && !gcs.schedule_enabled && gcs.next_run_at.is_none());
    let changed: Vec<String> = sqlx::query_scalar(
        "select changed_fields from admin_audit_events where action = 'backup.gcs_config_updated'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("backend change and secret removal audited together");
    assert!(changed.iter().any(|field| field == "storage_backend"));
    assert!(changed.iter().any(|field| field == "secret_access_key"));
    let missing_secret = s3_command("https://one.example.com", gcs.storage_revision, "ak", None);
    assert_eq!(
        repository
            .update_storage_settings(missing_secret, &context())
            .await
            .expect_err("switching back cannot reuse deleted credentials")
            .kind(),
        AdminStoreErrorKind::Invalid
    );
    let scheduled = verify_and_enable(&repository, gcs.storage_revision).await;
    let (unchanged, _) = repository
        .update_storage_settings(gcs_command(gcs.storage_revision), &context())
        .await
        .expect("save unchanged GCS configuration");
    assert_eq!(unchanged.storage_revision, gcs.storage_revision);
    assert_eq!(unchanged.last_verified_at, scheduled.last_verified_at);
    assert_eq!(unchanged.next_run_at, scheduled.next_run_at);
    assert!(unchanged.schedule_enabled);
    db.close().await;
}

#[tokio::test]
async fn gcs_records_lock_backend_and_bucket_but_keep_their_key_when_prefix_changes() {
    let Some(db) = TestDatabase::create("backup_gcs_identity").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let (gcs, _) = repository
        .update_storage_settings(gcs_command(1), &context())
        .await
        .expect("configure GCS without a secret");
    let scheduled = verify_and_enable(&repository, gcs.storage_revision).await;
    let task = seed(gcs.storage_revision, &"a".repeat(32), scheduled.next_run_at);
    assert!(
        repository
            .insert_scheduled_record(
                task.clone(),
                Some(Utc::now() + chrono::Duration::days(1)),
                "0 2 * * *",
                "Asia/Shanghai",
                scheduled.next_run_at,
                scheduled.retention_days,
            )
            .await
            .expect("enqueue GCS backup")
    );

    let mut other_bucket = gcs_command(gcs.storage_revision);
    other_bucket.bucket = "another-bucket".to_owned();
    for command in [
        other_bucket,
        storage_command("https://one.example.com", gcs.storage_revision),
    ] {
        assert_eq!(
            repository
                .update_storage_settings(command, &context())
                .await
                .expect_err("existing GCS records lock storage identity")
                .kind(),
            AdminStoreErrorKind::Conflict
        );
    }
    let mut new_prefix = gcs_command(gcs.storage_revision);
    new_prefix.prefix = "archive".to_owned();
    let (updated, _) = repository
        .update_storage_settings(new_prefix, &context())
        .await
        .expect("prefix change allowed");
    assert!(!updated.storage_verified() && !updated.schedule_enabled);
    let record = repository
        .load_backup_record(&task.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.object_key, task.object_key);
    db.close().await;
}

#[tokio::test]
async fn backup_lifecycle_transitions_through_deleting_and_hard_delete() {
    let Some(db) = TestDatabase::create("backup_lifecycle").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());

    let mut seed = seed(1, &"a".repeat(32), None);
    let created_at: chrono::DateTime<Utc> = "2026-08-01T23:59:59.123456Z".parse().unwrap();
    let expires_at = created_at + chrono::Duration::days(7);
    seed.created_at = created_at;
    seed.expires_at = Some(expires_at);
    let record = repository
        .insert_backup_record(seed, &context())
        .await
        .expect("insert queued");
    assert_eq!(record.status, BackupStatus::Queued);
    assert_eq!(record.attempt_count, 0);
    assert_eq!(record.created_at, created_at);
    assert_eq!(record.updated_at, created_at);
    assert_eq!(record.expires_at, Some(expires_at));

    let started_at = record.created_at + chrono::Duration::seconds(1);
    let claimed = repository
        .claim_backup("a", started_at)
        .await
        .expect("claim")
        .expect("claimed one task");
    assert_eq!(claimed.record.status, BackupStatus::Dumping);
    assert_eq!(claimed.record.attempt_count, 1);
    assert!(claimed.record.started_at.is_some());

    let update = StatusTransitionUpdate {
        size_bytes: Some(10),
        sha256: Some("a".repeat(64)),
        ..Default::default()
    };
    let uploading = repository
        .transition_status(
            &claimed,
            transition(BackupStatus::Dumping, BackupStatus::Uploading),
            update,
            started_at + chrono::Duration::seconds(1),
        )
        .await
        .expect("dump complete")
        .expect("transition matched");
    assert_eq!(uploading.status, BackupStatus::Uploading);
    assert_eq!(uploading.size_bytes, Some(10));

    let completed = repository
        .transition_status(
            &claimed,
            transition(BackupStatus::Uploading, BackupStatus::Completed),
            StatusTransitionUpdate::default(),
            started_at + chrono::Duration::seconds(2),
        )
        .await
        .expect("upload verified")
        .expect("transition matched");
    assert_eq!(completed.status, BackupStatus::Completed);
    assert!(completed.completed_at.is_some());
    assert!(
        repository
            .list_expired_records(expires_at - chrono::Duration::microseconds(1), 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repository
            .list_expired_records(expires_at, 1)
            .await
            .unwrap(),
        vec![completed]
    );

    let deleting = repository
        .transition_to_deleting(&record.id, expires_at, Some(&context()))
        .await
        .expect("to deleting")
        .expect("transition matched");
    assert_eq!(deleting.status, BackupStatus::Deleting);

    let delete = repository.claim_deletion("b").await.unwrap().unwrap();
    repository
        .delete_record(&delete)
        .await
        .expect("hard delete");
    assert!(
        repository
            .load_backup_record(&record.id)
            .await
            .expect("load after delete")
            .is_none()
    );

    db.close().await;
}

#[tokio::test]
async fn active_task_unique_index_blocks_second_queued() {
    let Some(db) = TestDatabase::create("backup_active_conflict").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());

    let record = repository
        .insert_backup_record(seed(1, &"a".repeat(32), None), &context())
        .await
        .expect("first queued");
    let error = repository
        .insert_backup_record(seed(1, &"b".repeat(32), None), &context())
        .await
        .expect_err("second queued must conflict");
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);

    // 第一个任务完成释放名额后，第二个可以插入
    let started_at = record.created_at + chrono::Duration::seconds(1);
    let completed_at = started_at + chrono::Duration::seconds(1);
    let claimed = repository
        .claim_backup("a", started_at)
        .await
        .expect("claim")
        .expect("claimed");
    repository
        .transition_status(
            &claimed,
            transition(BackupStatus::Dumping, BackupStatus::Failed),
            StatusTransitionUpdate {
                error_code: Some("backup.pg_dump_failed".to_owned()),
                error_message: Some("boom".to_owned()),
                completed_at: Some(completed_at),
                ..Default::default()
            },
            completed_at,
        )
        .await
        .expect("fail task");
    repository
        .insert_backup_record(seed(1, &"c".repeat(32), None), &context())
        .await
        .expect("third queued after terminal");

    db.close().await;
}

#[tokio::test]
async fn scheduled_insert_dedupes_by_logical_time() {
    let Some(db) = TestDatabase::create("backup_scheduled_dedup").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());

    let settings = enable_verified_schedule(&repository).await;
    let at = chrono::DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let next = Some(at + chrono::Duration::days(1));
    assert!(
        repository
            .insert_scheduled_record(
                seed(settings.storage_revision, &"a".repeat(32), Some(at)),
                next,
                "0 2 * * *",
                "Asia/Shanghai",
                settings.next_run_at,
                settings.retention_days,
            )
            .await
            .expect("first scheduled")
    );
    let later = Some(at + chrono::Duration::days(2));
    assert!(
        !repository
            .insert_scheduled_record(
                seed(settings.storage_revision, &"b".repeat(32), Some(at)),
                later,
                "0 2 * * *",
                "Asia/Shanghai",
                next,
                settings.retention_days,
            )
            .await
            .expect("dedup conflict returns false")
    );
    assert_eq!(repository.load_settings().await.unwrap().next_run_at, later);
    assert!(
        !repository
            .insert_scheduled_record(
                seed(settings.storage_revision, &"c".repeat(32), Some(at)),
                next,
                "0 2 * * *",
                "Asia/Shanghai",
                settings.next_run_at,
                settings.retention_days,
            )
            .await
            .expect("stale cursor cannot write")
    );
    assert_eq!(repository.load_settings().await.unwrap().next_run_at, later);

    db.close().await;
}

#[tokio::test]
async fn storage_identity_is_locked_once_records_exist() {
    let Some(db) = TestDatabase::create("backup_storage_identity").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());

    let (first, _) = repository
        .update_storage_settings(storage_command("https://one.example.com", 1), &context())
        .await
        .expect("configure storage with no records");

    let changed_endpoint = storage_command("https://two.example.com", first.storage_revision);
    // 尚无记录时允许切换 endpoint
    let (second, _) = repository
        .update_storage_settings(changed_endpoint, &context())
        .await
        .expect("endpoint change allowed with no records");

    repository
        .insert_backup_record(
            seed(second.storage_revision, &"a".repeat(32), None),
            &context(),
        )
        .await
        .expect("insert queued");

    for command in [
        storage_command("https://three.example.com", second.storage_revision),
        gcs_command(second.storage_revision),
    ] {
        let locked = repository
            .update_storage_settings(command, &context())
            .await
            .expect_err("existing S3 records lock storage identity");
        assert_eq!(locked.kind(), AdminStoreErrorKind::Conflict);
    }

    // 只轮换凭据与修改 prefix 仍然允许
    let rotation = {
        let mut command = s3_command(
            "https://two.example.com",
            second.storage_revision,
            "new-ak",
            Some("new-sk"),
        );
        command.prefix = "codex/production".to_owned();
        command
    };
    let (rotated, _) = repository
        .update_storage_settings(rotation, &context())
        .await
        .expect("credential rotation and prefix change allowed");
    let (updated, _) = repository
        .update_storage_settings(
            s3_command(
                "https://two.example.com",
                rotated.storage_revision,
                "new-ak",
                None,
            ),
            &context(),
        )
        .await
        .expect("prefix change keeps the rotated secret");
    assert!(
        updated
            .secret_access_key
            .is_some_and(|value| value.expose_secret() == "new-sk")
    );

    db.close().await;
}

#[tokio::test]
async fn schedule_update_persists_cursor_and_clears_on_disable() {
    let Some(db) = TestDatabase::create("backup_schedule_update").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());

    // 启用计划前必须先配置存储并通过连接测试（DB 约束要求）
    repository
        .update_storage_settings(storage_command("https://one.example.com", 1), &context())
        .await
        .expect("configure storage");
    let settings = repository.load_settings().await.expect("load settings");
    repository
        .record_verification(settings.storage_revision, Utc::now())
        .await
        .expect("verify storage");

    let enabled = repository
        .update_schedule_settings(
            UpdateBackupScheduleCommand {
                storage_revision: settings.storage_revision,
                schedule_enabled: true,
                cron_expression: "0 2 * * *".to_owned(),

                retention_days: 7,
                retention_count: 5,
            },
            Some(Utc::now() + chrono::Duration::hours(1)),
            &context(),
            Default::default(),
        )
        .await
        .expect("enable schedule");
    assert!(enabled.schedule_enabled);
    assert!(enabled.next_run_at.is_some());

    let disabled = repository
        .update_schedule_settings(
            UpdateBackupScheduleCommand {
                storage_revision: settings.storage_revision,
                schedule_enabled: false,
                cron_expression: "0 2 * * *".to_owned(),

                retention_days: 7,
                retention_count: 5,
            },
            None,
            &context(),
            Default::default(),
        )
        .await
        .expect("disable schedule");
    assert!(!disabled.schedule_enabled);
    assert!(disabled.next_run_at.is_none());

    db.close().await;
}

#[tokio::test]
async fn scheduled_insert_rejects_changed_schedule_and_stale_timezone_rebase() {
    let Some(db) = TestDatabase::create("backup_schedule_guard").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let old = enable_verified_schedule(&repository).await;
    let next = Utc::now() + chrono::Duration::hours(2);
    let stale = seed(old.storage_revision, &"e".repeat(32), Some(Utc::now()));
    assert!(
        !repository
            .insert_scheduled_record(
                stale,
                Some(next),
                "0 2 * * *",
                "Asia/Shanghai",
                old.next_run_at,
                old.retention_days + 1,
            )
            .await
            .unwrap()
    );
    assert_eq!(
        repository.load_settings().await.unwrap().next_run_at,
        old.next_run_at
    );
    for (mutation, expected_cursor) in [
        (
            "update backup_settings set cron_expression = '0 3 * * *'",
            old.next_run_at,
        ),
        (
            "update backup_settings set schedule_timezone = 'UTC'",
            old.next_run_at,
        ),
        (
            "update backup_settings set schedule_enabled = false, next_run_at = null",
            None,
        ),
    ] {
        sqlx::query("update backup_settings set schedule_enabled = true, cron_expression = '0 2 * * *', schedule_timezone = 'Asia/Shanghai', next_run_at = $1")
            .bind(old.next_run_at).execute(&db.pool).await.unwrap();
        sqlx::query(mutation).execute(&db.pool).await.unwrap();
        assert!(
            !repository
                .insert_scheduled_record(
                    seed(old.storage_revision, &"d".repeat(32), Some(Utc::now())),
                    Some(next),
                    "0 2 * * *",
                    "Asia/Shanghai",
                    old.next_run_at,
                    old.retention_days,
                )
                .await
                .unwrap()
        );
        assert!(
            !repository
                .advance_schedule_cursor(
                    next,
                    "0 2 * * *",
                    Some("Asia/Shanghai"),
                    old.next_run_at,
                    "UTC"
                )
                .await
                .unwrap()
        );
        let current = repository.load_settings().await.unwrap();
        assert_eq!(current.next_run_at, expected_cursor);
    }
    let count: i64 = sqlx::query_scalar("select count(*) from backup_records")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "obsolete schedule never queues a task");
    db.close().await;
}

#[tokio::test]
async fn manual_backup_mutations_roll_back_when_their_audit_cannot_be_written() {
    let Some(db) = TestDatabase::create("backup_atomic_audit").await else {
        return;
    };
    let repository = PgBackupRepository::new(db.pool.clone());
    let seed = seed(1, &"d".repeat(32), None);
    let backup_id = seed.id.clone();
    sqlx::query("alter table admin_audit_events add constraint reject_backup_audit check (action not in ('backup.created', 'backup.delete_requested')) not valid")
        .execute(&db.pool).await.expect("inject audit rejection");
    assert!(
        repository
            .insert_backup_record(seed.clone(), &context())
            .await
            .is_err()
    );
    assert!(
        repository
            .load_backup_record(&backup_id)
            .await
            .expect("load rolled back create")
            .is_none()
    );
    sqlx::query("alter table admin_audit_events drop constraint reject_backup_audit")
        .execute(&db.pool)
        .await
        .expect("restore audit writes");
    let record = repository
        .insert_backup_record(seed, &context())
        .await
        .expect("create with audit");
    let started_at = record.created_at + chrono::Duration::seconds(1);
    let claimed = repository
        .claim_backup("a", started_at)
        .await
        .expect("claim backup fixture")
        .expect("queued backup is claimed");
    repository
        .transition_status(
            &claimed,
            transition(BackupStatus::Dumping, BackupStatus::Failed),
            StatusTransitionUpdate {
                error_code: Some("test_failure".to_owned()),
                error_message: Some("synthetic fixture failure".to_owned()),
                ..Default::default()
            },
            started_at + chrono::Duration::seconds(1),
        )
        .await
        .expect("finish backup fixture")
        .expect("running backup becomes failed");
    sqlx::query("alter table admin_audit_events add constraint reject_backup_audit check (action <> 'backup.delete_requested') not valid")
        .execute(&db.pool).await.expect("reject deletion audit");
    assert!(
        repository
            .transition_to_deleting(
                &backup_id,
                started_at + chrono::Duration::seconds(2),
                Some(&context()),
            )
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .load_backup_record(&backup_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        BackupStatus::Failed
    );
    sqlx::query("alter table admin_audit_events drop constraint reject_backup_audit")
        .execute(&db.pool)
        .await
        .expect("restore deletion audit");
    assert!(
        repository
            .transition_to_deleting(
                &backup_id,
                started_at + chrono::Duration::seconds(3),
                Some(&context()),
            )
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        repository
            .transition_to_deleting(
                &backup_id,
                started_at + chrono::Duration::seconds(4),
                Some(&context()),
            )
            .await
            .unwrap()
            .is_none()
    );
    let events: Vec<(String, String, String)> = sqlx::query_as(
        "select action, entity_ref, admin_request_id from admin_audit_events where entity_kind = 'backup' order by created_at, id"
    ).fetch_all(&db.pool).await.expect("read committed audit events");
    assert_eq!(
        events,
        vec![
            (
                "backup.created".to_owned(),
                backup_id.clone(),
                context().request_id
            ),
            (
                "backup.delete_requested".to_owned(),
                backup_id,
                context().request_id
            ),
        ]
    );
    db.close().await;
}

#[tokio::test]
async fn backup_takeover_fences_old_writers_and_isolates_archive_keys() {
    let Some(db) = TestDatabase::create("backup_takeover").await else {
        return;
    };
    let first = PgBackupRepository::new(db.pool.clone());
    let other = PgBackupRepository::new(db.pool.clone());
    let task = seed(1, &"a".repeat(32), None);
    first
        .insert_backup_record(task.clone(), &context())
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        first.claim_backup("a", Utc::now()),
        other.claim_backup("b", Utc::now())
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.is_some(), b.is_some());
    let old = a.or(b).unwrap();
    assert!(first.renew_claim(&old).await.unwrap());
    let upload = || transition(BackupStatus::Dumping, BackupStatus::Uploading);
    let complete = || transition(BackupStatus::Uploading, BackupStatus::Completed);
    let metadata = || StatusTransitionUpdate {
        size_bytes: Some(42),
        sha256: Some("1".repeat(64)),
        ..Default::default()
    };
    let previous = first
        .transition_status(&old, upload(), metadata(), Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(previous.object_key, old.upload_key());
    let expire = || async {
        sqlx::query("update backup_records set lease_until = clock_timestamp() - interval '1 second' where id=$1")
            .bind(&task.id).execute(&db.pool).await.unwrap();
    };
    expire().await;
    assert!(!first.renew_claim(&old).await.unwrap());
    let current = other
        .claim_backup("replacement", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.generation, old.generation + 1);
    assert_eq!(current.record.object_key, previous.object_key);
    assert!(
        first
            .transition_status(&old, complete(), Default::default(), Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    other
        .transition_status(
            &current,
            transition(BackupStatus::Uploading, BackupStatus::Dumping),
            Default::default(),
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
    let next = other
        .transition_status(&current, upload(), metadata(), Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.object_key, current.upload_key());
    assert_ne!(next.object_key, previous.object_key);
    other
        .transition_status(&current, complete(), Default::default(), Utc::now())
        .await
        .unwrap()
        .unwrap();
    first
        .transition_to_deleting(&task.id, Utc::now(), None)
        .await
        .unwrap()
        .unwrap();
    let cleaner = first.claim_deletion("first").await.unwrap().unwrap();
    assert_eq!(cleaner.retired_keys, [previous.object_key]);
    assert!(other.claim_deletion("next").await.unwrap().is_none());
    expire().await;
    let next = other.claim_deletion("next").await.unwrap().unwrap();
    assert!(!first.delete_record(&cleaner).await.unwrap());
    assert!(other.delete_record(&next).await.unwrap());
    db.close().await;
}
