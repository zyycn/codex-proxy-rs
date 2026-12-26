//! 备份设置、计划、手动创建、记录、下载与删除路由

//!
//! 路径统一位于 `/api/admin/settings/backups/*`，内部由独立 `BackupService` 承担业务

use crate::SessionState;

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use gateway_admin::model::backup::{
    BackupBackend, BackupRecord, BackupSettings, BackupStatus, BackupTriggerKind,
    ConnectionTestResult, UpdateBackupScheduleCommand, UpdateBackupStorageCommand,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use super::{
    AdminAuth, AdminEnvelope, AdminError, AdminJson, AdminPageData, AdminQuery, AdminResponse,
    PageMeta, wire::map_admin_service_error,
};

/// 读写响应只公开 Secret 的配置状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSettingsView {
    pub storage_revision: u64,
    pub storage_backend: &'static str,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_configured: bool,
    pub prefix: Option<String>,
    pub force_path_style: bool,
    pub verified: bool,
    pub schedule_enabled: bool,
    pub cron_expression: Option<String>,
    pub retention_days: u32,
    pub retention_count: u32,
    pub next_run_at: Option<DateTime<Utc>>,
    pub next_run_at_display: Option<String>,
    pub last_verified_at: Option<DateTime<Utc>>,
    pub last_verified_at_display: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub updated_at_display: String,
}

impl From<(BackupSettings, crate::time::TimePresenter)> for BackupSettingsView {
    fn from((settings, time): (BackupSettings, crate::time::TimePresenter)) -> Self {
        let verified = settings.storage_verified();
        Self {
            storage_revision: settings.storage_revision,
            storage_backend: settings.storage_backend.as_str(),
            endpoint: settings.endpoint,
            region: settings.region,
            bucket: settings.bucket,
            access_key_id: settings.access_key_id,
            secret_configured: settings.secret_access_key.is_some(),
            prefix: settings.prefix,
            force_path_style: settings.force_path_style,
            verified,
            schedule_enabled: settings.schedule_enabled,
            cron_expression: settings.cron_expression,
            retention_days: settings.retention_days,
            retention_count: settings.retention_count,
            next_run_at_display: settings
                .next_run_at
                .as_ref()
                .map(|value| time.datetime(value)),
            next_run_at: settings.next_run_at,
            last_verified_at_display: settings
                .last_verified_at
                .as_ref()
                .map(|value| time.datetime(value)),
            last_verified_at: settings.last_verified_at,
            updated_at_display: time.datetime(&settings.updated_at),
            updated_at: settings.updated_at,
        }
    }
}

/// 未指定后端的请求沿用 S3 合同，GCS 仅接受桶名和可选前缀
#[derive(Deserialize)]
#[serde(
    tag = "storageBackend",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UpdateBackupStorageRequest {
    S3(S3StorageRequest),
    Gcs {
        storage_revision: u64,
        bucket: String,
        #[serde(default)]
        prefix: String,
    },
    #[serde(untagged)]
    ImplicitS3(S3StorageRequest),
}

/// 更新 S3 存储配置请求；`secretAccessKey` 缺省表示保留旧值
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct S3StorageRequest {
    storage_revision: u64,
    endpoint: String,
    region: String,
    bucket: String,
    access_key_id: String,
    secret_access_key: Option<String>,
    prefix: String,
    force_path_style: bool,
}

impl From<UpdateBackupStorageRequest> for UpdateBackupStorageCommand {
    fn from(value: UpdateBackupStorageRequest) -> Self {
        match value {
            UpdateBackupStorageRequest::Gcs {
                storage_revision,
                bucket,
                prefix,
            } => Self {
                storage_revision,
                backend: BackupBackend::Gcs,
                bucket,
                prefix,
            },
            UpdateBackupStorageRequest::S3(request)
            | UpdateBackupStorageRequest::ImplicitS3(request) => Self {
                storage_revision: request.storage_revision,
                backend: BackupBackend::S3 {
                    endpoint: request.endpoint,
                    region: request.region,
                    access_key_id: request.access_key_id,
                    secret_access_key: request.secret_access_key.map(SecretString::from),
                    force_path_style: request.force_path_style,
                },
                bucket: request.bucket,
                prefix: request.prefix,
            },
        }
    }
}

/// 更新调度配置请求
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateBackupScheduleRequest {
    pub storage_revision: u64,
    pub schedule_enabled: bool,
    pub cron_expression: String,
    pub retention_days: u32,
    pub retention_count: u32,
}

/// 备份记录 wire 视图
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecordView {
    pub id: String,
    pub trigger_kind: String,
    pub status: String,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub scheduled_at_display: Option<String>,
    pub object_key: String,
    pub size_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub attempt_count: u32,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub started_at_display: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
    pub completed_at_display: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub expires_at_display: Option<String>,
    pub created_at: DateTime<Utc>,
    pub created_at_display: String,
    pub updated_at: DateTime<Utc>,
    pub updated_at_display: String,
}

impl From<(BackupRecord, crate::time::TimePresenter)> for BackupRecordView {
    fn from((record, time): (BackupRecord, crate::time::TimePresenter)) -> Self {
        Self {
            id: record.id,
            trigger_kind: record.trigger_kind.to_string(),
            status: record.status.to_string(),
            scheduled_at_display: record
                .scheduled_at
                .as_ref()
                .map(|value| time.datetime(value)),
            scheduled_at: record.scheduled_at,
            object_key: record.object_key,
            size_bytes: record.size_bytes,
            sha256: record.sha256,
            attempt_count: record.attempt_count,
            error_code: record.error_code,
            error_message: record.error_message,
            started_at_display: record.started_at.as_ref().map(|value| time.datetime(value)),
            started_at: record.started_at,
            completed_at_display: record
                .completed_at
                .as_ref()
                .map(|value| time.datetime(value)),
            completed_at: record.completed_at,
            expires_at_display: record.expires_at.as_ref().map(|value| time.datetime(value)),
            expires_at: record.expires_at,
            created_at_display: time.datetime(&record.created_at),
            created_at: record.created_at,
            updated_at_display: time.datetime(&record.updated_at),
            updated_at: record.updated_at,
        }
    }
}

/// 记录列表查询参数
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecordsQuery {
    pub page: Option<u32>,
    pub page_size: Option<u16>,
    pub status: Option<String>,
    pub trigger: Option<String>,
}

/// 下载地址请求
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupIdRequest {
    pub backup_id: String,
}

/// 下载地址响应
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadUrlView {
    pub url: String,
    pub file_name: String,
    pub expires_in_seconds: u64,
}

impl From<gateway_admin::model::backup::DownloadUrlResult> for DownloadUrlView {
    fn from(result: gateway_admin::model::backup::DownloadUrlResult) -> Self {
        Self {
            url: result.url,
            file_name: result.file_name,
            expires_in_seconds: result.expires_in.as_secs(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestBackupStorageRequest {
    storage_revision: u64,
}

/// 连接测试响应
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestView {
    pub storage_revision: u64,
    pub ok: bool,
    pub stage: String,
    pub code: Option<String>,
    pub message: String,
}

impl From<(u64, ConnectionTestResult)> for ConnectionTestView {
    fn from((storage_revision, result): (u64, ConnectionTestResult)) -> Self {
        Self {
            storage_revision,
            ok: result.ok,
            stage: result.stage.to_owned(),
            code: result.code.map(str::to_owned),
            message: result.message,
        }
    }
}

/// 构造固定 GET/POST 备份路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/admin/settings/backups", get(backup_settings::<S>))
        .route(
            "/api/admin/settings/backups/storage/update",
            post(update_backup_storage::<S>),
        )
        .route(
            "/api/admin/settings/backups/storage/test",
            post(test_backup_storage::<S>),
        )
        .route(
            "/api/admin/settings/backups/schedule/update",
            post(update_backup_schedule::<S>),
        )
        .route(
            "/api/admin/settings/backups/records",
            get(backup_records::<S>),
        )
        .route(
            "/api/admin/settings/backups/create",
            post(create_backup::<S>),
        )
        .route(
            "/api/admin/settings/backups/download-url",
            post(download_backup_url::<S>),
        )
        .route(
            "/api/admin/settings/backups/delete",
            post(delete_backup::<S>),
        )
}

async fn backup_settings<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let settings = state
        .admin_services()
        .backups()
        .load_settings()
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(BackupSettingsView::from((settings, time))),
    ))
}

async fn update_backup_storage<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateBackupStorageRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let settings = state
        .admin_services()
        .backups()
        .update_storage(&auth.context().mutation_context(), request.into())
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(BackupSettingsView::from((settings, time))),
    ))
}

async fn test_backup_storage<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<TestBackupStorageRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .backups()
        .test_connection(&auth.context().mutation_context(), request.storage_revision)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(ConnectionTestView::from((request.storage_revision, result))),
    ))
}

async fn update_backup_schedule<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateBackupScheduleRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = UpdateBackupScheduleCommand {
        storage_revision: request.storage_revision,
        schedule_enabled: request.schedule_enabled,
        cron_expression: request.cron_expression,
        retention_days: request.retention_days,
        retention_count: request.retention_count,
    };
    let settings = state
        .admin_services()
        .backups()
        .update_schedule(&auth.context().mutation_context(), command)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(BackupSettingsView::from((settings, time))),
    ))
}

async fn backup_records<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<BackupRecordsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let page_size = gateway_admin::model::PageSize::new(query.page_size.unwrap_or(20))
        .map_err(|_| AdminError::bad_request("pageSize 不合法"))?;
    let page = query.page.unwrap_or(1);
    if page == 0 {
        return Err(AdminError::bad_request("page 不合法"));
    }
    let status = match query.status.as_deref() {
        None => None,
        Some(value) => BackupStatus::parse(value)
            .map(Some)
            .ok_or_else(|| AdminError::bad_request("status 不合法"))?,
    };
    let trigger = match query.trigger.as_deref() {
        None => None,
        Some(value) => BackupTriggerKind::parse(value)
            .map(Some)
            .ok_or_else(|| AdminError::bad_request("trigger 不合法"))?,
    };
    let domain_query = gateway_admin::model::backup::BackupRecordListQuery {
        page,
        page_size,
        status,
        trigger,
    };
    let page_result = state
        .admin_services()
        .backups()
        .list_records(domain_query)
        .await
        .map_err(map_service_error)?;
    let meta = PageMeta::new(
        page_result.page,
        u32::from(page_result.page_size.get()),
        page_result.total,
        page_result.total_pages(),
    );
    let items: Vec<BackupRecordView> = page_result
        .items
        .into_iter()
        .map(|value| BackupRecordView::from((value, time)))
        .collect();
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(AdminPageData::new(items, meta)),
    ))
}

async fn create_backup<S>(
    auth: AdminAuth,
    State(state): State<S>,
    body: Option<AdminJson<CreateBackupRequest>>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let expires_in_days = body.and_then(|body| body.0.expires_in_days);
    let record = state
        .admin_services()
        .backups()
        .create_backup(&auth.context().mutation_context(), expires_in_days)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::ACCEPTED,
        AdminEnvelope::ok(BackupRecordView::from((record, time))),
    ))
}

/// 创建备份请求；`expiresInDays` 为 0 或缺省表示不设置过期时间
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateBackupRequest {
    pub expires_in_days: Option<u32>,
}

async fn download_backup_url<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<BackupIdRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .backups()
        .download_url(&auth.context().mutation_context(), &request.backup_id)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(DownloadUrlView::from(result)),
    ))
}

async fn delete_backup<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<BackupIdRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let record = state
        .admin_services()
        .backups()
        .delete_backup(&auth.context().mutation_context(), &request.backup_id)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(BackupRecordView::from((record, time))),
    ))
}

fn map_service_error(error: gateway_admin::model::AdminError) -> AdminError {
    map_admin_service_error(error)
}
