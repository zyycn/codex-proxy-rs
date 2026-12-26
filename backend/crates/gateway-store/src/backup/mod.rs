//! 备份对象存储与 `pg_dump` 基础设施适配器

mod archive;
mod gcs;
pub mod pg_dump;
mod s3;
mod snapshot;
pub mod staging;

use std::time::Duration;

use gateway_admin::{
    model::backup::{
        BackupBackend, BackupError, BackupObjectMetadata, BackupStorageConfig, ConnectionTestResult,
    },
    ports::backup::{BackupObjectStorePort, UploadObjectRequest},
};

/// 按当前配置分派对象存储操作，未选用的后端不初始化凭据
#[derive(Default)]
pub struct ObjectStoreAdapter {
    s3: s3::S3ObjectStoreAdapter,
    gcs: gcs::GcsObjectStoreAdapter,
}

impl ObjectStoreAdapter {
    fn backend(&self, config: &BackupStorageConfig) -> &dyn BackupObjectStorePort {
        match config.backend {
            BackupBackend::S3 { .. } => &self.s3,
            BackupBackend::Gcs => &self.gcs,
        }
    }
}

#[async_trait::async_trait]
impl BackupObjectStorePort for ObjectStoreAdapter {
    async fn test_connection(
        &self,
        config: &BackupStorageConfig,
    ) -> Result<ConnectionTestResult, BackupError> {
        self.backend(config).test_connection(config).await
    }

    async fn upload_file(
        &self,
        config: &BackupStorageConfig,
        request: UploadObjectRequest,
    ) -> Result<(), BackupError> {
        self.backend(config).upload_file(config, request).await
    }

    async fn head_object(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<Option<BackupObjectMetadata>, BackupError> {
        self.backend(config).head_object(config, object_key).await
    }

    async fn delete_object(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<(), BackupError> {
        self.backend(config).delete_object(config, object_key).await
    }

    async fn presigned_download(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
        file_name: &str,
        ttl: Duration,
    ) -> Result<String, BackupError> {
        self.backend(config)
            .presigned_download(config, object_key, file_name, ttl)
            .await
    }
}
