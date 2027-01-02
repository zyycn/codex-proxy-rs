//! 账号管理路由与 HTTP handler 编排

use gateway_admin::model::problem::{ArrayItem, CommonError};
use gateway_core::engine::probe::AccountProbeTarget;

use crate::SessionState;

use super::super::wire::ConfigRevisionData;
use super::*;

/// 构造统一账号管理路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .merge(super::devices::router::<S>())
        .merge(super::schedules::router::<S>())
        .merge(super::import_tasks::router::<S>())
        .route(LIST_ACCOUNTS_PATH, get(list_accounts::<S>))
        .route(
            super::concurrency::ACCOUNT_CONCURRENCY_PATH,
            get(super::concurrency::account_concurrency::<S>),
        )
        .route(ACCOUNT_DETAIL_PATH, get(account_detail::<S>))
        .route(EXPORT_ACCOUNTS_PATH, get(export_accounts::<S>))
        .route(IMPORT_ACCOUNTS_PATH, post(import_accounts::<S>))
        .route(REFRESH_ACCOUNT_PATH, post(refresh_account::<S>))
        .route(RECOVER_ACCOUNT_PATH, post(recover_account::<S>))
        .route(UPDATE_ACCOUNT_PATH, post(update_account::<S>))
        .route(DELETE_ACCOUNTS_PATH, post(delete_accounts::<S>))
        .route(BATCH_UPDATE_ACCOUNTS_PATH, post(batch_update_accounts::<S>))
        .route(ACCOUNT_QUOTA_PATH, get(account_quota::<S>))
        .route(ACCOUNT_SUBSCRIPTION_PATH, get(account_subscription::<S>))
        .route(ACCOUNT_PERSONAL_INFO_PATH, get(account_personal_info::<S>))
        .route(
            ACCOUNT_QUOTA_FORECAST_PATH,
            get(account_quota_forecast::<S>),
        )
        .route(
            ACCOUNT_PROFILE_AVATAR_PATH,
            get(account_profile_avatar::<S>),
        )
        .route(
            ACCOUNT_RESET_CREDIT_AUTOMATION_PATH,
            get(account_reset_credit_automation::<S>)
                .post(set_account_reset_credit_automation::<S>),
        )
        .route(
            ACCOUNT_RESET_CREDITS_PATH,
            get(account_reset_credits::<S>).post(consume_account_reset_credit::<S>),
        )
        .route(REFRESH_ACCOUNT_QUOTA_PATH, post(refresh_account_quota::<S>))
        .route(ACCOUNT_MODELS_PATH, get(account_models::<S>))
        .route(ACCOUNT_MODEL_CATALOG_PATH, get(account_model_catalog::<S>))
        .route(
            REFRESH_ACCOUNT_MODELS_PATH,
            post(refresh_account_models::<S>),
        )
        .route(
            TEST_ACCOUNT_CONNECTION_PATH,
            get(test_account_connection::<S>),
        )
        .route(
            START_ACCOUNT_AUTHORIZATION_PATH,
            post(start_account_authorization::<S>),
        )
        .route(
            COMPLETE_ACCOUNT_AUTHORIZATION_PATH,
            post(complete_account_authorization::<S>),
        )
}

const BATCH_UPDATE_ACCOUNTS_PATH: &str = "/api/admin/accounts/batch-update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = BATCH_UPDATE_ACCOUNTS_PATH, request_body = BatchUpdateAccountsRequest,
    responses((status = 200, body = BatchUpdatedAccountsData))
))]
async fn batch_update_accounts<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<BatchUpdateAccountsRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let command = request.into_command()?;
    let result = state
        .admin_services()
        .accounts()
        .batch_update(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BatchUpdatedAccountsData::from(result),
    ))
}

const LIST_ACCOUNTS_PATH: &str = "/api/admin/accounts";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_ACCOUNTS_PATH, params(ListQuery),
    responses((status = 200, body = AccountPageData))
))]
async fn list_accounts<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ListQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = query.validate()?;
    let page = command.page;
    let page_size = command.page_size.get();
    let result = state.admin_services().accounts().list(command).await?;
    let data = account_page_data(result, page, page_size, Utc::now(), time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const ACCOUNT_DETAIL_PATH: &str = "/api/admin/accounts/detail";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_DETAIL_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountDetailData))
))]
async fn account_detail<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = query.into_id()?;
    let (result, configuration) = state
        .admin_services()
        .accounts()
        .detail(&account_id)
        .await?;
    let data = AccountDetailData {
        account: account_view(result, Utc::now(), time),
        credential_configuration: configuration.map(provider_document_value),
    };
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const EXPORT_ACCOUNTS_PATH: &str = "/api/admin/accounts/export";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = EXPORT_ACCOUNTS_PATH, params(AccountExportQuery),
    responses((status = 200, body = AccountExportData))
))]
async fn export_accounts<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountExportQuery>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let ids = query.into_ids()?;
    let result = state
        .admin_services()
        .accounts()
        .export(&auth.context().mutation_context(), ids)
        .await?;
    let data = AccountExportData::from((result, time));
    let mut response = AdminResponse::new(StatusCode::OK, data).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

const IMPORT_ACCOUNTS_PATH: &str = "/api/admin/accounts/import";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = IMPORT_ACCOUNTS_PATH, request_body = AccountImportRequest,
    responses((status = 201, body = AccountImportData))
))]
async fn import_accounts<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountImportRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    super::credentials::validate_platform_icons(
        &state,
        request
            .settings
            .as_ref()
            .and_then(|settings| settings.platform_icon.as_deref())
            .as_slice(),
    )
    .await?;
    let (provider, command) = request.into_command(auth.context().mutation_context())?;
    let result = state
        .admin_services()
        .credentials()
        .for_provider(&provider)?
        .import_document(command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        AccountImportData::from_result(result),
    ))
}

const START_ACCOUNT_AUTHORIZATION_PATH: &str = "/api/admin/accounts/oauth/start";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = START_ACCOUNT_AUTHORIZATION_PATH, request_body = StartAccountAuthorizationRequest,
    responses((status = 201, body = AccountAuthorizationData))
))]
async fn start_account_authorization<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<StartAccountAuthorizationRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let (provider, command) = request.into_command(auth.context().mutation_context())?;
    let result = state
        .admin_services()
        .credentials()
        .for_provider(&provider)?
        .start_authorization(command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        AccountAuthorizationData::from(result),
    ))
}

const COMPLETE_ACCOUNT_AUTHORIZATION_PATH: &str = "/api/admin/accounts/oauth/complete";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = COMPLETE_ACCOUNT_AUTHORIZATION_PATH, request_body = CompleteAccountAuthorizationRequest,
    responses((status = 201, body = AccountMutationData))
))]
async fn complete_account_authorization<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<CompleteAccountAuthorizationRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    super::credentials::validate_platform_icons(
        &state,
        request
            .settings
            .as_ref()
            .and_then(|settings| settings.platform_icon.as_deref())
            .as_slice(),
    )
    .await?;
    let (provider, command) = request.into_command(auth.context().mutation_context())?;
    let result = state
        .admin_services()
        .credentials()
        .complete_authorization(&provider, command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        AccountMutationData::from(result),
    ))
}

const UPDATE_ACCOUNT_PATH: &str = "/api/admin/accounts/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_ACCOUNT_PATH, request_body = UpdateAccountRequest,
    responses((status = 200, body = UpdatedAccountData))
))]
async fn update_account<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<UpdateAccountRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    super::credentials::validate_platform_icons(
        &state,
        request.platform_icon.as_deref().as_slice(),
    )
    .await?;
    let (command, connection) = request.into_command()?;
    let context = auth.context().mutation_context();
    let result = if let Some(provider_material) = connection {
        let account_id = ProviderAccountId::new(command.account_id.clone())
            .map_err(|_| CommonError::Internal)?;
        let result = state
            .admin_services()
            .credentials()
            .for_account(&account_id)
            .await?
            .rotate(RotateCredential {
                mutation: CredentialMutation {
                    context,
                    account_id,
                },
                settings: Some(command),
                provider_material,
            })
            .await?;
        AccountUpdateResult {
            account_id: result.account_id,
            config_revision: result.config_revision,
        }
    } else {
        state
            .admin_services()
            .accounts()
            .update(&context, command)
            .await?
    };
    Ok(AdminResponse::new(
        StatusCode::OK,
        UpdatedAccountData::from(result),
    ))
}

const DELETE_ACCOUNTS_PATH: &str = "/api/admin/accounts/delete";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DELETE_ACCOUNTS_PATH, request_body = Vec<super::credentials::AccountDeletionItem>,
    responses((status = 200, body = super::super::wire::BatchResponse<ConfigRevisionData>))
))]
async fn delete_accounts<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<Vec<super::credentials::AccountDeletionItem>>,
) -> Result<impl IntoResponse, AdminError> {
    let items = request
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            item.into_item()
                .map_err(|error| error.at_item(ArrayItem::Object(index)))
        })
        .collect::<Result<_, _>>()?;
    let results = state
        .admin_services()
        .credentials()
        .delete(&auth.context().mutation_context(), items)
        .await?;
    Ok(super::super::wire::batch_response(
        results,
        |config_revision| ConfigRevisionData { config_revision },
    ))
}

const REFRESH_ACCOUNT_PATH: &str = "/api/admin/accounts/refresh";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REFRESH_ACCOUNT_PATH, request_body = AccountRefreshRequest,
    responses((status = 200, body = AccountRefreshData))
))]
async fn refresh_account<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountRefreshRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = request.into_command()?;
    let result = state
        .admin_services()
        .accounts()
        .refresh(&auth.context().mutation_context(), account_id)
        .await?;
    let data = account_refresh_data(result, Utc::now(), time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const RECOVER_ACCOUNT_PATH: &str = "/api/admin/accounts/recover";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = RECOVER_ACCOUNT_PATH, request_body = AccountActionRequest,
    responses((status = 200, body = AccountRefreshData))
))]
async fn recover_account<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountActionRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = request.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .recover(&auth.context().mutation_context(), account_id)
        .await?;
    let data = account_refresh_data(result, Utc::now(), time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const ACCOUNT_QUOTA_PATH: &str = "/api/admin/accounts/quota";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_QUOTA_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountQuotaData))
))]
async fn account_quota<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .quota(&account_id, false)
        .await?;
    let data = AccountQuotaData {
        account: account_view(result, Utc::now(), time),
    };
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const ACCOUNT_QUOTA_FORECAST_PATH: &str = "/api/admin/accounts/quota-forecast";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_QUOTA_FORECAST_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountQuotaForecastData))
))]
async fn account_quota_forecast<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .quota_forecast(&account_id)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountQuotaForecastData::from((
            result,
            crate::time::TimePresenter::new(state.admin_services().timezone()),
        )),
    ))
}

const ACCOUNT_SUBSCRIPTION_PATH: &str = "/api/admin/accounts/subscription";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_SUBSCRIPTION_PATH, params(AccountSubscriptionQuery),
    responses((status = 200, body = Option<AccountSubscriptionData>))
))]
async fn account_subscription<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountSubscriptionQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = AccountIdQuery {
        account_id: query.account_id,
    }
    .into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .subscription(&account_id, query.expected_proxy_id.as_deref())
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        result
            .filter(|value| value.expires_at.is_some() || value.plan_type.is_some())
            .map(|value| AccountSubscriptionData::from((value, time))),
    ))
}

const ACCOUNT_PERSONAL_INFO_PATH: &str = "/api/admin/accounts/personal-info";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_PERSONAL_INFO_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountPersonalInfoData))
))]
async fn account_personal_info<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .personal_info(&account_id)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountPersonalInfoData::from((result, time)),
    ))
}

const ACCOUNT_PROFILE_AVATAR_PATH: &str = "/api/admin/accounts/profile-avatar";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_PROFILE_AVATAR_PATH, params(AccountProfileAvatarQuery),
    responses((status = 200, content(
        (inline(crate::admin::wire::BinaryBody) = "image/*"),
        (inline(crate::admin::wire::BinaryBody) = "application/octet-stream")
    )))
))]
async fn account_profile_avatar<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountProfileAvatarQuery>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    let account_id = query.into_id()?;
    let avatar = state
        .admin_services()
        .accounts()
        .profile_avatar(&account_id)
        .await?;
    Ok(profile_avatar_response(avatar))
}

/// 将 Provider 头像流投影为受保护的同源 HTTP 响应
#[must_use]
pub fn profile_avatar_response(avatar: ProviderProfileAvatar) -> Response {
    let ProviderProfileAvatar {
        content_type,
        content_length,
        etag,
        body,
    } = avatar;
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        content_type
            .and_then(|value| HeaderValue::from_str(&value).ok())
            .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream")),
    );
    if let Some(value) =
        content_length.and_then(|length| HeaderValue::from_str(&length.to_string()).ok())
    {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Some(value) = etag.and_then(|value| HeaderValue::from_str(&value).ok()) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    response
}

const REFRESH_ACCOUNT_QUOTA_PATH: &str = "/api/admin/accounts/quota/refresh";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REFRESH_ACCOUNT_QUOTA_PATH, request_body = AccountActionRequest,
    responses((status = 200, body = AccountQuotaData))
))]
async fn refresh_account_quota<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountActionRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = request.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .quota(&account_id, true)
        .await?;
    let data = AccountQuotaData {
        account: account_view(result, Utc::now(), time),
    };
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const ACCOUNT_RESET_CREDITS_PATH: &str = "/api/admin/accounts/reset-credits";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_RESET_CREDITS_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountResetCreditsData))
))]
async fn account_reset_credits<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .reset_credits(&auth.context().mutation_context(), account_id)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountResetCreditsData::from((result, time)),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ACCOUNT_RESET_CREDITS_PATH, request_body = AccountResetCreditConsumeRequest,
    responses((status = 200, body = AccountResetCreditResultData))
))]
async fn consume_account_reset_credit<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountResetCreditConsumeRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let command = request.into_command()?;
    let result = state
        .admin_services()
        .accounts()
        .consume_reset_credit(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountResetCreditResultData::from((result, time)),
    ))
}

const ACCOUNT_MODELS_PATH: &str = "/api/admin/accounts/models";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_MODELS_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountModelsData))
))]
async fn account_models<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .models(&account_id, false)
        .await?;
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let data = account_models_data(result, time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const ACCOUNT_MODEL_CATALOG_PATH: &str = "/api/admin/accounts/models/catalog";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_MODEL_CATALOG_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountModelCatalogData))
))]
async fn account_model_catalog<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let account_id = query.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .model_catalog_document(&account_id)
        .await?;
    let data = AccountModelCatalogData::try_from(result).map_err(|_| CommonError::Internal)?;
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const REFRESH_ACCOUNT_MODELS_PATH: &str = "/api/admin/accounts/models/refresh";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REFRESH_ACCOUNT_MODELS_PATH, request_body = AccountActionRequest,
    responses((status = 200, body = AccountModelsData))
))]
async fn refresh_account_models<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountActionRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let account_id = request.into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .models(&account_id, true)
        .await?;
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let data = account_models_data(result, time);
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const TEST_ACCOUNT_CONNECTION_PATH: &str = "/api/admin/accounts/connection-test";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = TEST_ACCOUNT_CONNECTION_PATH, params(AccountTestQuery),
    responses((status = 200, body = std::collections::BTreeMap<String, serde_json::Value>, content_type = "text/event-stream"))
))]
async fn test_account_connection<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountTestQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let (account_id, upstream_model) = query.into_command()?;
    let stream = state
        .admin_services()
        .accounts()
        .test_connection(
            AccountProbeTarget::ConnectionTest(account_id),
            upstream_model,
        )
        .await?
        .map(move |event| {
            let event = AccountConnectionTestEvent::from((event, time));
            let data = serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_owned());
            Ok(Event::default().data(data))
        });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

const ACCOUNT_RESET_CREDIT_AUTOMATION_PATH: &str = "/api/admin/accounts/reset-credits/automation";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = ACCOUNT_RESET_CREDIT_AUTOMATION_PATH, params(AccountIdQuery),
    responses((status = 200, body = AccountResetCreditAutomationData))
))]
async fn account_reset_credit_automation<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let result = state
        .admin_services()
        .accounts()
        .reset_credit_automation_status(query.into_id()?)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountResetCreditAutomationData::from((result, time)),
    ))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ACCOUNT_RESET_CREDIT_AUTOMATION_PATH, request_body = AccountResetCreditAutomationRequest,
    responses((status = 200, body = AccountResetCreditAutomationData))
))]
async fn set_account_reset_credit_automation<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<AccountResetCreditAutomationRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let account_id = AccountIdQuery {
        account_id: request.account_id,
    }
    .into_id()?;
    let result = state
        .admin_services()
        .accounts()
        .set_reset_credit_automation(
            &auth.context().mutation_context(),
            account_id,
            request.enabled,
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AccountResetCreditAutomationData::from((result, time)),
    ))
}
