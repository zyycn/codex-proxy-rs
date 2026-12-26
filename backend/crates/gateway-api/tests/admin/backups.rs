//! 备份存储配置的请求边界与脱敏响应测试

use gateway_admin::model::backup::{
    BackupBackend, BackupSettings, BackupStorageBackend, UpdateBackupStorageCommand,
};
use gateway_api::admin::backups::{BackupSettingsView, UpdateBackupStorageRequest};
use serde_json::json;

#[test]
fn backup_settings_report_secret_presence_without_serializing_the_secret() {
    for (storage_backend, name, configured) in [
        (BackupStorageBackend::S3, "s3", false),
        (BackupStorageBackend::S3, "s3", true),
        (BackupStorageBackend::Gcs, "gcs", false),
    ] {
        let settings = BackupSettings {
            storage_revision: 1,
            storage_backend,
            endpoint: None,
            region: None,
            bucket: Some("example-bucket".into()),
            access_key_id: None,
            secret_access_key: configured.then(|| secrecy::SecretString::from("fixture-secret")),
            prefix: Some(String::new()),
            force_path_style: false,
            schedule_enabled: false,
            cron_expression: None,
            schedule_timezone: None,
            retention_days: 0,
            retention_count: 0,
            next_run_at: None,
            last_verified_at: None,
            updated_at: chrono::Utc::now(),
        };
        let response = serde_json::to_value(BackupSettingsView::from((
            settings,
            gateway_api::TimePresenter::new(Default::default()),
        )))
        .unwrap();
        assert_eq!(response["storageBackend"], name);
        assert_eq!(response["secretConfigured"], configured);
        assert!(response.get("secretAccessKey").is_none());
        assert!(!response.to_string().contains("fixture-secret"));
    }
}

#[test]
fn gcs_accepts_a_bucket_alone_and_rejects_credentials_or_endpoint_overrides() {
    let body = json!({"storageBackend": "gcs", "storageRevision": 7, "bucket": "example-bucket"});
    let request: UpdateBackupStorageRequest = serde_json::from_value(body.clone()).unwrap();
    let command = UpdateBackupStorageCommand::from(request);
    assert!(matches!(command.backend, BackupBackend::Gcs));
    assert_eq!(command.storage_revision, 7);
    assert_eq!(command.bucket, "example-bucket");
    assert!(command.prefix.is_empty());

    for (key, value) in [
        ("endpoint", json!("https://example.com")),
        ("region", json!("auto")),
        ("accessKeyId", json!("fixture-id")),
        ("secretAccessKey", json!("fixture-secret")),
        ("forcePathStyle", json!(false)),
        ("unknown", json!(null)),
    ] {
        let mut mixed = body.clone();
        mixed[key] = value;
        assert!(
            serde_json::from_value::<UpdateBackupStorageRequest>(mixed).is_err(),
            "{key}"
        );
    }
}

#[test]
fn only_s3_can_omit_the_backend_and_reuse_a_saved_secret() {
    let mut body = json!({
        "storageRevision": 1, "endpoint": "https://example.com", "region": "auto",
        "bucket": "example-bucket", "accessKeyId": "fixture-id",
        "prefix": "backup", "forcePathStyle": false
    });
    for backend in [None, Some("s3")] {
        if let Some(name) = backend {
            body["storageBackend"] = json!(name);
        }
        let request: UpdateBackupStorageRequest = serde_json::from_value(body.clone()).unwrap();
        assert!(matches!(
            UpdateBackupStorageCommand::from(request).backend,
            BackupBackend::S3 {
                secret_access_key: None,
                ..
            }
        ));
    }
    for backend in ["gcs", "unknown"] {
        body["storageBackend"] = json!(backend);
        assert!(serde_json::from_value::<UpdateBackupStorageRequest>(body.clone()).is_err());
    }
}
