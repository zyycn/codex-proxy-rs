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
    BackupRecord, BackupSettings, BackupStatus, BackupTriggerKind, ConnectionTestResult,
    UpdateBackupScheduleCommand, UpdateBackupStorageCommand,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::{ToSchema, openapi::Ref};

use super::{AdminAuth, AdminError, AdminJson, AdminPageData, AdminQuery, AdminResponse, PageMeta};

/// 读写响应只公开 Secret 的配置状态
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSettingsView {
    pub storage_revision: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub endpoint: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub region: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub bucket: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub access_key_id: Option<String>,
    pub secret_configured: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub prefix: Option<String>,
    pub force_path_style: bool,
    pub verified: bool,
    pub schedule_enabled: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub cron_expression: Option<String>,
    pub retention_days: u32,
    pub retention_count: u32,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_run_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_run_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_verified_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_verified_at_display: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub updated_at_display: String,
}

impl From<(BackupSettings, crate::time::TimePresenter)> for BackupSettingsView {
    fn from((settings, time): (BackupSettings, crate::time::TimePresenter)) -> Self {
        let verified = settings.storage_verified();
        Self {
            storage_revision: settings.storage_revision,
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

/// 更新 S3 存储配置请求；`secretAccessKey` 缺省表示保留旧值
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateBackupStorageRequest {
    pub storage_revision: u64,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: Option<String>,
    pub prefix: String,
    pub force_path_style: bool,
}

/// 更新调度配置请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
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
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecordView {
    pub id: String,
    #[cfg_attr(feature = "openapi", schema(value_type = BackupTriggerKind))]
    pub trigger_kind: String,
    #[cfg_attr(feature = "openapi", schema(value_type = BackupStatus))]
    pub status: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub scheduled_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub scheduled_at_display: Option<String>,
    pub object_key: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub size_bytes: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub sha256: Option<String>,
    pub attempt_count: u32,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub error_code: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub error_message: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub started_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub started_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub completed_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub completed_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub expires_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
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
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecordsQuery {
    #[cfg_attr(feature = "openapi", param(default = 1, minimum = 1))]
    pub page: Option<u32>,
    #[cfg_attr(feature = "openapi", param(default = 20, minimum = 1, maximum = 200))]
    pub page_size: Option<u16>,
    #[cfg_attr(feature = "openapi", param(value_type = Option<BackupStatus>))]
    pub status: Option<String>,
    #[cfg_attr(feature = "openapi", param(value_type = Option<BackupTriggerKind>))]
    pub trigger: Option<String>,
}

/// 下载地址请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupIdRequest {
    pub backup_id: String,
}

/// 下载地址响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestBackupStorageRequest {
    storage_revision: u64,
}

/// 连接测试响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestView {
    pub storage_revision: u64,
    pub ok: bool,
    pub stage: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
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

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    // 请求体可省略，若提供 JSON 则须为对象，使用 Option<T> 会额外允许 null
    #[openapi(
        components(schemas(CreateBackupRequest)),
        paths(
            backup_settings,
            update_backup_storage,
            test_backup_storage,
            update_backup_schedule,
            backup_records,
            create_backup,
            download_backup_url,
            delete_backup
        )
    )]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

/// 构造固定 GET/POST 备份路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(BACKUP_SETTINGS_PATH, get(backup_settings::<S>))
        .route(UPDATE_BACKUP_STORAGE_PATH, post(update_backup_storage::<S>))
        .route(TEST_BACKUP_STORAGE_PATH, post(test_backup_storage::<S>))
        .route(
            UPDATE_BACKUP_SCHEDULE_PATH,
            post(update_backup_schedule::<S>),
        )
        .route(BACKUP_RECORDS_PATH, get(backup_records::<S>))
        .route(CREATE_BACKUP_PATH, post(create_backup::<S>))
        .route(DOWNLOAD_BACKUP_URL_PATH, post(download_backup_url::<S>))
        .route(DELETE_BACKUP_PATH, post(delete_backup::<S>))
}

const BACKUP_SETTINGS_PATH: &str = "/api/admin/settings/backups";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = BACKUP_SETTINGS_PATH,
    responses((status = 200, body = BackupSettingsView))
))]
async fn backup_settings<S>(
    _auth: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let settings = state.admin_services().backups().load_settings().await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BackupSettingsView::from((settings, time)),
    ))
}

const UPDATE_BACKUP_STORAGE_PATH: &str = "/api/admin/settings/backups/storage/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_BACKUP_STORAGE_PATH,
    request_body = UpdateBackupStorageRequest,
    responses((status = 200, body = BackupSettingsView))
))]
async fn update_backup_storage<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateBackupStorageRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = UpdateBackupStorageCommand {
        storage_revision: request.storage_revision,
        endpoint: request.endpoint,
        region: request.region,
        bucket: request.bucket,
        access_key_id: request.access_key_id,
        secret_access_key: request.secret_access_key.map(SecretString::from),
        prefix: request.prefix,
        force_path_style: request.force_path_style,
    };
    let settings = state
        .admin_services()
        .backups()
        .update_storage(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BackupSettingsView::from((settings, time)),
    ))
}

const TEST_BACKUP_STORAGE_PATH: &str = "/api/admin/settings/backups/storage/test";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = TEST_BACKUP_STORAGE_PATH,
    request_body = TestBackupStorageRequest,
    responses((status = 200, body = ConnectionTestView))
))]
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
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        ConnectionTestView::from((request.storage_revision, result)),
    ))
}

const UPDATE_BACKUP_SCHEDULE_PATH: &str = "/api/admin/settings/backups/schedule/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_BACKUP_SCHEDULE_PATH,
    request_body = UpdateBackupScheduleRequest,
    responses((status = 200, body = BackupSettingsView))
))]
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
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BackupSettingsView::from((settings, time)),
    ))
}

const BACKUP_RECORDS_PATH: &str = "/api/admin/settings/backups/records";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = BACKUP_RECORDS_PATH,
    params(BackupRecordsQuery),
    responses((status = 200, body = AdminPageData<BackupRecordView>))
))]
async fn backup_records<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<BackupRecordsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let page_size = crate::validation::page_size(query.page_size.unwrap_or(20))?;
    let page = query.page.unwrap_or(1);
    if page == 0 {
        return Err(AdminError::field_range("page", 1, u32::MAX as usize));
    }
    let status = match query.status.as_deref() {
        None => None,
        Some(value) => BackupStatus::parse(value)
            .map(Some)
            .ok_or_else(|| AdminError::invalid_field("status"))?,
    };
    let trigger = match query.trigger.as_deref() {
        None => None,
        Some(value) => BackupTriggerKind::parse(value)
            .map(Some)
            .ok_or_else(|| AdminError::invalid_field("trigger"))?,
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
        .await?;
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
        AdminPageData::new(items, meta),
    ))
}

const CREATE_BACKUP_PATH: &str = "/api/admin/settings/backups/create";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CREATE_BACKUP_PATH,
    request_body = ref(Ref::from_schema_name(CreateBackupRequest::name()).ref_location),
    responses((status = 202, body = BackupRecordView))
))]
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
        .await?;
    Ok(AdminResponse::new(
        StatusCode::ACCEPTED,
        BackupRecordView::from((record, time)),
    ))
}

/// 创建备份请求；`expiresInDays` 为 0 或缺省表示不设置过期时间
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateBackupRequest {
    pub expires_in_days: Option<u32>,
}

const DOWNLOAD_BACKUP_URL_PATH: &str = "/api/admin/settings/backups/download-url";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DOWNLOAD_BACKUP_URL_PATH,
    request_body = BackupIdRequest,
    responses((status = 200, body = DownloadUrlView))
))]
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
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        DownloadUrlView::from(result),
    ))
}

const DELETE_BACKUP_PATH: &str = "/api/admin/settings/backups/delete";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DELETE_BACKUP_PATH,
    request_body = BackupIdRequest,
    responses((status = 200, body = BackupRecordView))
))]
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
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BackupRecordView::from((record, time)),
    ))
}
