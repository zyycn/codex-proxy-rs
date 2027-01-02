//! 后台导入任务的有界请求与安全结果投影

use axum::extract::DefaultBodyLimit;
use gateway_admin::model::import_tasks::{
    ImportItemStatus, ImportTaskDetail, ImportTaskInput, ImportTaskSummary, SubmitImportTask,
    validate_import_count,
};
use sha2::{Digest as _, Sha256};

use super::*;
use crate::SessionState;

const TASKS_PATH: &str = "/api/admin/accounts/import-tasks";
const DETAIL_PATH: &str = "/api/admin/accounts/import-tasks/detail";
const STOP_PATH: &str = "/api/admin/accounts/import-tasks/stop";

#[cfg(feature = "openapi")]
pub(super) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(submit, list, detail, stop))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

pub(super) fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(TASKS_PATH, get(list::<S>).post(submit::<S>))
        .route(DETAIL_PATH, get(detail::<S>))
        .route(STOP_PATH, post(stop::<S>))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = CreateAccountImportTaskRequest))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmitRequest {
    submission_id: String,
    #[cfg_attr(feature = "openapi", schema(min_items = 1, max_items = 200))]
    items: Vec<AccountImportRequest>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema, utoipa::IntoParams), schema(as = AccountImportTaskId), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskId {
    task_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AccountImportTask))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SummaryView {
    task_id: String,
    #[cfg_attr(feature = "openapi", schema(format = DateTime))]
    created_at: String,
    created_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true, format = DateTime))]
    finished_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    finished_at_display: Option<String>,
    stop_requested: bool,
    total: usize,
    counts: CountsView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AccountImportCounts))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CountsView {
    pending: usize,
    running: usize,
    succeeded: usize,
    failed: usize,
    unknown: usize,
    skipped: usize,
    imported_accounts: usize,
}

impl From<(ImportTaskSummary, crate::time::TimePresenter)> for SummaryView {
    fn from((task, time): (ImportTaskSummary, crate::time::TimePresenter)) -> Self {
        let counts = task.counts;
        Self {
            task_id: task.task_id.to_string(),
            created_at_display: time.label(task.created_at, "%m-%d %H:%M:%S"),
            created_at: task.created_at.to_rfc3339(),
            finished_at_display: task
                .finished_at
                .map(|value| time.label(value, "%m-%d %H:%M:%S")),
            finished_at: task.finished_at.map(|at| at.to_rfc3339()),
            stop_requested: task.stop_requested,
            total: task.total,
            counts: CountsView {
                pending: counts.pending,
                running: counts.running,
                succeeded: counts.succeeded,
                failed: counts.failed,
                unknown: counts.unknown,
                skipped: counts.skipped,
                imported_accounts: counts.imported_accounts,
            },
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AccountImportTaskDetail))]
#[derive(Serialize)]
struct DetailView {
    #[serde(flatten)]
    summary: SummaryView,
    items: Vec<ItemView>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AccountImportTaskItem))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemView {
    index: usize,
    provider: String,
    status: ImportItemStatus,
    account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    problem: Option<gateway_admin::model::problem::Problem>,
}

impl From<(ImportTaskDetail, crate::time::TimePresenter)> for DetailView {
    fn from((task, time): (ImportTaskDetail, crate::time::TimePresenter)) -> Self {
        Self {
            summary: SummaryView::from((task.summary, time)),
            items: task
                .items
                .into_iter()
                .map(|item| ItemView {
                    index: item.index,
                    provider: item.provider.to_string(),
                    status: item.status,
                    account_ids: item
                        .account_ids
                        .into_iter()
                        .map(|id| id.to_string())
                        .collect(),
                    problem: item.problem,
                })
                .collect(),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = AccountImportTaskList))]
#[derive(Serialize)]
struct ListView {
    items: Vec<SummaryView>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = TASKS_PATH, operation_id = "create_account_import_task", request_body = SubmitRequest,
    responses((status = 202, body = SummaryView))
))]
async fn submit<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<SubmitRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let submission_id = Uuid::parse_str(&request.submission_id)
        .map_err(|_| AdminError::invalid_field("submissionId"))?;
    if submission_id.is_nil() {
        return Err(AdminError::invalid_field("submissionId"));
    }
    validate_import_count(request.items.len())?;
    let icons: Vec<_> = request
        .items
        .iter()
        .filter_map(|item| item.settings.as_ref()?.platform_icon.as_deref())
        .collect();
    super::credentials::validate_platform_icons(&state, &icons).await?;
    let encoded =
        serde_json::to_vec(&request.items).map_err(|_| AdminError::invalid_field("items"))?;
    let fingerprint = Sha256::digest(&encoded).into();
    drop(encoded);
    let context = auth.context().mutation_context();
    let items = request
        .items
        .into_iter()
        .map(|item| {
            let (provider, command) = item.into_command(context.clone())?;
            Ok(ImportTaskInput { provider, command })
        })
        .collect::<Result<Vec<_>, WireValidationError>>()?;
    let task = state
        .admin_services()
        .import_tasks()
        .submit(SubmitImportTask {
            submission_id,
            fingerprint,
            context,
            items,
        })
        .await?;
    Ok(AdminResponse::new(
        StatusCode::ACCEPTED,
        SummaryView::from((task, time)),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = TASKS_PATH, operation_id = "list_account_import_tasks",
    responses((status = 200, body = ListView))
))]
async fn list<S>(auth: AdminAuth, State(state): State<S>) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let items = state
        .admin_services()
        .import_tasks()
        .list(&auth.context().mutation_context())
        .await?
        .into_iter()
        .map(|value| SummaryView::from((value, time)))
        .collect();
    Ok(AdminResponse::new(StatusCode::OK, ListView { items }))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = DETAIL_PATH, operation_id = "get_account_import_task", params(TaskId),
    responses((status = 200, body = DetailView))
))]
async fn detail<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<TaskId>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let task = state
        .admin_services()
        .import_tasks()
        .detail(
            &auth.context().mutation_context(),
            parse_task_id(&query.task_id)?,
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        DetailView::from((task, time)),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = STOP_PATH, operation_id = "stop_account_import_task", request_body = TaskId,
    responses((status = 200, body = DetailView))
))]
async fn stop<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<TaskId>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let task = state
        .admin_services()
        .import_tasks()
        .stop(
            &auth.context().mutation_context(),
            parse_task_id(&request.task_id)?,
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        DetailView::from((task, time)),
    ))
}

fn parse_task_id(value: &str) -> Result<Uuid, AdminError> {
    Uuid::parse_str(value).map_err(|_| AdminError::invalid_field("taskId"))
}
