//! Google Cloud Storage 原生对象操作、ADC 鉴权与 V4 签名下载

use std::{io::Cursor, time::Duration};

use chrono::{DateTime, Utc};
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};
use google_cloud_storage::builder::storage::SignedUrlBuilder;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncSeek, AsyncSeekExt as _, SeekFrom};
use tokio::sync::OnceCell;
use uuid::Uuid;

use gateway_admin::{
    model::backup::{
        BackupError, BackupObjectMetadata, BackupStorageConfig, ConnectionTestResult,
        ConnectionTestStage, code,
    },
    ports::backup::{BackupObjectStorePort, UploadObjectRequest},
};
use gateway_core::lifecycle::CancellationToken;

const ORIGIN: &str = "https://storage.googleapis.com";
const CHUNK_SIZE: usize = 8 * 1024 * 1024;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct GcsObjectStoreAdapter {
    client: OnceCell<GcsClient>,
}

struct GcsClient {
    http: Client,
    credentials: AccessTokenCredentials,
}

impl GcsObjectStoreAdapter {
    async fn client(&self) -> Result<&GcsClient, BackupError> {
        self.client
            .get_or_try_init(|| async {
                let http = Client::builder()
                    .https_only(true)
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(10))
                    .timeout(CONTROL_TIMEOUT)
                    .build()
                    .map_err(|_| unavailable())?;
                let credentials = Builder::default()
                    .build_access_token_credentials()
                    .map_err(|_| auth_failed())?;
                Ok(GcsClient { http, credentials })
            })
            .await
    }
}

impl GcsClient {
    async fn authorized(&self, request: RequestBuilder) -> Result<RequestBuilder, BackupError> {
        let token = tokio::time::timeout(CONTROL_TIMEOUT, self.credentials.access_token())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| auth_failed())?;
        Ok(request.bearer_auth(token.token))
    }

    async fn object(
        &self,
        method: Method,
        bucket: &str,
        key: &str,
    ) -> Result<Response, BackupError> {
        let mut url = Url::parse(ORIGIN).map_err(|_| unavailable())?;
        url.path_segments_mut()
            .map_err(|_| unavailable())?
            .extend(["storage", "v1", "b", bucket, "o", key]);
        self.authorized(self.http.request(method, url))
            .await?
            .send()
            .await
            .map_err(|_| unavailable())
    }

    // SDK 的高层上传接口不暴露会话 URI，直接使用 JSON API 以便在取消时主动中止会话
    async fn upload(
        &self,
        bucket: &str,
        key: &str,
        metadata: &BackupObjectMetadata,
        source: impl AsyncRead + AsyncSeek + Unpin,
        cancellation: &CancellationToken,
    ) -> Result<(), BackupError> {
        let start = self
            .http
            .post(format!("{ORIGIN}/upload/storage/v1/b/{bucket}/o"))
            .query(&[
                ("uploadType", "resumable"),
                ("name", key),
                ("ifGenerationMatch", "0"),
            ])
            .header("X-Upload-Content-Length", metadata.size_bytes)
            .json(&json!({
                "contentType": "application/octet-stream",
                "metadata": {
                    "backup-id": metadata.backup_id,
                    "created-at": metadata.created_at.to_rfc3339(),
                    "sha256": metadata.sha256,
                }
            }));
        let start = self.authorized(start).await?;
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let response = start.send().await.map_err(|_| unavailable())?;
        ensure_success(&response)?;
        // 会话 URI 本身即凭据，只允许向 GCS 发送归档，不记录 URL 或透传底层错误
        let session = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.starts_with("https://storage.googleapis.com/"))
            .and_then(|value| Url::parse(value).ok())
            .ok_or_else(upload_failed)?;
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(cancelled()),
            result = self.upload_chunks(&session, source, metadata.size_bytes) => result,
        };
        if let Err(error) = result {
            let abort = self
                .http
                .delete(session)
                .header(header::CONTENT_LENGTH, 0)
                .send()
                .await;
            // JSON API 确认取消返回 499，已过期的会话也无需再清理
            return Err(match abort {
                Ok(response) if matches!(response.status().as_u16(), 499 | 404 | 410) => error,
                _ => error.with_cleanup_failure("CancelResumableUpload", &upload_failed(), false),
            });
        }
        Ok(())
    }

    async fn upload_chunks(
        &self,
        session: &Url,
        mut source: impl AsyncRead + AsyncSeek + Unpin,
        size: u64,
    ) -> Result<(), BackupError> {
        let mut offset = 0;
        loop {
            let length = (size - offset).min(CHUNK_SIZE as u64) as usize;
            let mut chunk = vec![0; length];
            source
                .read_exact(&mut chunk)
                .await
                .map_err(|_| read_failed())?;
            let end = offset + length as u64 - 1;
            let response = self
                .http
                .put(session.clone())
                .timeout(Duration::from_secs(300))
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {offset}-{end}/{size}"),
                )
                .body(chunk)
                .send()
                .await
                .map_err(|_| unavailable())?;
            if response.status() != StatusCode::PERMANENT_REDIRECT {
                ensure_success(&response)?;
                return if end + 1 == size {
                    Ok(())
                } else {
                    Err(upload_failed())
                };
            }
            // 308 可能只确认分片的一部分，按服务端已持久化的位置续传
            let last = response
                .headers()
                .get(header::RANGE)
                .and_then(|header| header.to_str().ok())
                .and_then(|range| range.strip_prefix("bytes=0-"))
                .and_then(|last| last.parse::<u64>().ok())
                .filter(|last| (offset..=end).contains(last) && last + 1 < size)
                .ok_or_else(upload_failed)?;
            offset = last + 1;
            if last != end {
                source
                    .seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|_| read_failed())?;
            }
        }
    }
}

#[derive(Deserialize)]
struct Object {
    size: String,
    metadata: Metadata,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Metadata {
    backup_id: String,
    sha256: String,
    created_at: DateTime<Utc>,
}

#[async_trait::async_trait]
impl BackupObjectStorePort for GcsObjectStoreAdapter {
    async fn test_connection(
        &self,
        config: &BackupStorageConfig,
    ) -> Result<ConnectionTestResult, BackupError> {
        let id = Uuid::new_v4().to_string();
        let key = if config.prefix.is_empty() {
            format!(".probe/{id}")
        } else {
            format!("{}/.probe/{id}", config.prefix)
        };
        let body = b"backup-connection-test";
        let metadata = BackupObjectMetadata::new(
            id,
            hex::encode(Sha256::digest(body)),
            Utc::now(),
            body.len() as u64,
        );
        let mut stage = ConnectionTestStage::PutObject;
        let result = async {
            let client = self.client().await?;
            client
                .upload(
                    &config.bucket,
                    &key,
                    &metadata,
                    Cursor::new(body),
                    &CancellationToken::new(),
                )
                .await?;
            stage = ConnectionTestStage::HeadObject;
            if self.head_object(config, &key).await?.as_ref() != Some(&metadata) {
                return Err(verification_failed());
            }
            stage = ConnectionTestStage::GetObject;
            let url = self
                .presigned_download(config, &key, "probe", Duration::from_secs(300))
                .await?;
            let response = client
                .http
                .get(url)
                .send()
                .await
                .map_err(|_| unavailable())?;
            ensure_success(&response)?;
            if response.bytes().await.map_err(|_| unavailable())?.as_ref() != body {
                return Err(verification_failed());
            }
            stage = ConnectionTestStage::DeleteObject;
            Ok(())
        }
        .await;
        let cleanup = self.delete_object(config, &key).await;
        let failure = match (result, cleanup) {
            (Err(error), Err(cleanup)) => {
                Some(error.with_cleanup_failure("DeleteObject", &cleanup, false))
            }
            (Err(error), _) | (_, Err(error)) => Some(error),
            _ => None,
        };
        Ok(ConnectionTestResult {
            ok: failure.is_none(),
            stage: stage.as_str(),
            code: failure.as_ref().map(BackupError::code),
            message: failure
                .as_ref()
                .map_or("连接测试成功", BackupError::message)
                .to_owned(),
        })
    }

    async fn upload_file(
        &self,
        config: &BackupStorageConfig,
        request: UploadObjectRequest,
    ) -> Result<(), BackupError> {
        if request.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let file = tokio::fs::File::open(request.source)
            .await
            .map_err(|_| read_failed())?;
        let size = file.metadata().await.map_err(|_| read_failed())?.len();
        if size == 0 || size != request.metadata.size_bytes {
            return Err(read_failed());
        }
        self.client()
            .await?
            .upload(
                &config.bucket,
                &request.object_key,
                &request.metadata,
                file,
                &request.cancellation,
            )
            .await
    }

    async fn head_object(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<Option<BackupObjectMetadata>, BackupError> {
        let response = self
            .client()
            .await?
            .object(Method::GET, &config.bucket, object_key)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure_success(&response)?;
        let object: Object = response.json().await.map_err(|_| verification_failed())?;
        Ok(Some(BackupObjectMetadata::new(
            object.metadata.backup_id,
            object.metadata.sha256,
            object.metadata.created_at,
            object.size.parse().map_err(|_| verification_failed())?,
        )))
    }

    async fn delete_object(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
    ) -> Result<(), BackupError> {
        let response = self
            .client()
            .await?
            .object(Method::DELETE, &config.bucket, object_key)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        ensure_success(&response)
    }

    async fn presigned_download(
        &self,
        config: &BackupStorageConfig,
        object_key: &str,
        file_name: &str,
        ttl: Duration,
    ) -> Result<String, BackupError> {
        let signer = Builder::default()
            .build_signer()
            .map_err(|_| signing_failed())?;
        let signed = SignedUrlBuilder::for_object(
            format!("projects/_/buckets/{}", config.bucket),
            object_key,
        )
        .with_expiration(ttl)
        .with_query_param(
            "response-content-disposition",
            format!("attachment; filename=\"{file_name}\""),
        )
        .sign_with(&signer);
        tokio::time::timeout(CONTROL_TIMEOUT, signed)
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| signing_failed())
    }
}

fn ensure_success(response: &Response) -> Result<(), BackupError> {
    match response.status() {
        status if status.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED => Err(auth_failed()),
        StatusCode::FORBIDDEN => Err(BackupError::new(
            code::GCS_PERMISSION_DENIED,
            "GCS 拒绝访问，请检查对象权限".into(),
        )),
        _ => Err(BackupError::new(
            code::UPSTREAM_FAILURE,
            "GCS 对象请求失败".into(),
        )),
    }
}

fn unavailable() -> BackupError {
    BackupError::new(code::STORE_UNAVAILABLE, "无法连接 GCS 服务".into())
}

fn auth_failed() -> BackupError {
    BackupError::new(
        code::GCS_AUTH_FAILED,
        "GCS 身份验证失败，请检查应用默认凭据".into(),
    )
}

fn signing_failed() -> BackupError {
    BackupError::new(
        code::GCS_SIGNING_FAILED,
        "GCS 下载签名失败，请检查服务账号和 signBlob 权限".into(),
    )
}

fn verification_failed() -> BackupError {
    BackupError::new(code::REMOTE_VERIFICATION_FAILED, "GCS 对象校验失败".into())
}

fn read_failed() -> BackupError {
    BackupError::new(code::GCS_UPLOAD_FAILED, "暂存归档无法读取或大小不符".into())
}

fn upload_failed() -> BackupError {
    BackupError::new(code::GCS_UPLOAD_FAILED, "GCS 上传会话响应无效".into())
}

fn cancelled() -> BackupError {
    BackupError::new(code::CANCELLED, "上传已取消".into())
}
