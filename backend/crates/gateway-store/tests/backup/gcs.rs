//! GCS 归档上传边界与私有桶端到端验证

use std::{path::Path, time::Duration};

use chrono::Utc;
use gateway_admin::{
    model::backup::{BackupBackend, BackupError, BackupObjectMetadata, BackupStorageConfig, code},
    ports::backup::{BackupObjectStorePort, UploadObjectRequest},
};
use gateway_core::lifecycle::CancellationToken;
use gateway_store::backup::ObjectStoreAdapter;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

fn config(bucket: String) -> BackupStorageConfig {
    BackupStorageConfig {
        storage_revision: 1,
        bucket,
        prefix: format!("cpr-test-{}/备份 +%#", Uuid::new_v4()),
        backend: BackupBackend::Gcs,
    }
}

fn upload(config: &BackupStorageConfig, file: &Path, data: &[u8]) -> UploadObjectRequest {
    UploadObjectRequest {
        object_key: format!("{}/archive.sql.gz", config.prefix),
        source: file.to_owned(),
        metadata: BackupObjectMetadata::new(
            "backup_test".into(),
            hex::encode(Sha256::digest(data)),
            Utc::now(),
            data.len() as u64,
        ),
        cancellation: CancellationToken::new(),
    }
}

#[tokio::test]
async fn cancellation_and_invalid_archives_stop_before_authentication() {
    let store = ObjectStoreAdapter::default();
    let config = config("example-bucket".into());
    let file = tempfile::NamedTempFile::new().unwrap();
    let request = upload(&config, file.path(), b"expected");
    request.cancellation.cancel();
    let error = store.upload_file(&config, request).await.unwrap_err();
    assert_eq!(error.code(), code::CANCELLED);

    for data in [b"".as_slice(), b"x"] {
        std::fs::write(file.path(), data).unwrap();
        let request = upload(&config, file.path(), b"expected");
        let error = store.upload_file(&config, request).await.unwrap_err();
        assert_eq!(error.code(), code::GCS_UPLOAD_FAILED);
    }
}

#[tokio::test]
#[ignore = "需要专用私有桶 CPR_TEST_GCS_BUCKET 和支持签名下载的 ADC"]
async fn private_bucket_round_trip_checks_signed_bytes_metadata_and_deletion() {
    let store = ObjectStoreAdapter::default();
    let mut config = config(std::env::var("CPR_TEST_GCS_BUCKET").unwrap());
    if let Ok(root) = std::env::var("CPR_TEST_GCS_PREFIX") {
        config.prefix = format!("{root}/{}", config.prefix);
    }
    let probe = store.test_connection(&config).await.unwrap();
    assert!(probe.ok, "{probe:?}");

    let file = tempfile::NamedTempFile::new().unwrap();
    let mut data = vec![0u8; 20 * 1024 * 1024 + 1];
    for (index, part) in data.chunks_mut(1024 * 1024).enumerate() {
        part.fill(index as u8);
    }
    std::fs::write(file.path(), &data).unwrap();
    let request = upload(&config, file.path(), &data);
    let key = request.object_key.clone();
    let expected = request.metadata.clone();
    let download_failed = |_| BackupError::new(code::UPSTREAM_FAILURE, "签名下载失败".into());
    let result = async {
        store.upload_file(&config, request).await?;
        let metadata = store.head_object(&config, &key).await?;
        let url = store
            .presigned_download(&config, &key, "backup.sql.gz", Duration::from_secs(300))
            .await?;
        let download = reqwest::get(url)
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(download_failed)?;
        let disposition = download.headers().get("content-disposition").cloned();
        let body = download.bytes().await.map_err(download_failed)?;
        Ok::<_, BackupError>((metadata, disposition, body))
    }
    .await;
    store.delete_object(&config, &key).await.unwrap();
    let (metadata, disposition, body) = result.unwrap();
    assert_eq!(metadata, Some(expected));
    assert_eq!(
        disposition.unwrap(),
        "attachment; filename=\"backup.sql.gz\""
    );
    assert!(body.as_ref() == data);
    store.delete_object(&config, &key).await.unwrap();
    assert!(store.head_object(&config, &key).await.unwrap().is_none());
}
