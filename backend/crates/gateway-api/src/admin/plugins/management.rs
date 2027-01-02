//! 插件管理页面、资源、授权回调与页面模型请求的 HTTP 边界

use crate::data_plane::generation::{
    GenerationEndpoint, GenerationHttpRequest, ResponseAuthorization, execute_prepared_generation,
};
use gateway_admin::model::problem::CommonError;
use gateway_admin::model::problem::InputError;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{
        ConnectInfo, DefaultBodyLimit, Extension, Request, State, rejection::BytesRejection,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use base64::Engine as _;
use futures::future::BoxFuture;
use gateway_admin::model::plugins::management::{
    PluginManagementRequest, PluginManagementResponse, PluginManagementTarget,
    StartPluginManagementCallback,
};
use gateway_core::{
    error::{GatewayError, GatewayErrorKind},
    policy::ClientApiKeyId,
};
use headers::{ETag, HeaderMapExt as _, IfNoneMatch};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::middleware::headers::{decode_headers, encode_headers};
use crate::{
    SessionState,
    admin::{AdminAuth, AdminError, AdminJson, AdminPath, AdminQuery, AdminResponse},
    data_plane::{
        error::{gateway_error_response, protocol_error_response},
        responses::decode_request_with_body,
    },
};

const MAXIMUM_BODY_BYTES: usize = 1024 * 1024;
const MAXIMUM_MODEL_BODY_BYTES: usize = 8 * 1024 * 1024;
// 传输归属由宿主写入，不能用插件可覆盖的安全响应头识别管理错误
const PLUGIN_RESPONSE_HEADER: &str = "x-cpr-plugin-response";
// HTML/SVG 即使被直接导航打开也不能获得管理端 origin；执行入口由隔离 iframe 的消息桥承载
const RESOURCE_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' blob:; style-src 'unsafe-inline' blob:; img-src data: blob:; font-src data: blob:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

const VIEWS_PATH: &str = "/api/admin/plugins/extensions";
const START_CALLBACK_PATH: &str =
    "/api/admin/plugins/extensions/{instance_id}/{artifact_sha256}/{revision}/callback-tickets";
const HANDLE_PATH: &str =
    "/api/admin/plugins/extensions/{instance_id}/{artifact_sha256}/{revision}/api/{*path}";
const RESOURCES_PATH: &str =
    "/api/admin/plugins/extensions/{instance_id}/{artifact_sha256}/{revision}/resources";
const RESOURCE_PATH: &str =
    "/api/admin/plugins/extensions/{instance_id}/{artifact_sha256}/{revision}/resources/{*path}";
const PUBLIC_RESOURCE_PATH: &str =
    "/plugins/resources/{instance_id}/{artifact_sha256}/{revision}/{*path}";
const CALLBACK_PATH: &str = "/plugins/callbacks/{instance_id}/{artifact_sha256}/{revision}/{*path}";
const MODEL_RESPONSES_PATH: &str =
    "/api/admin/plugins/extensions/{instance_id}/{artifact_sha256}/{revision}/models/responses";

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(VIEWS_PATH, get(views::<S>))
        .route(START_CALLBACK_PATH, post(start_callback::<S>))
        .route(HANDLE_PATH, any(handle::<S>))
        .route(RESOURCES_PATH, post(resources::<S>))
        .route(RESOURCE_PATH, get(resource::<S>))
}

pub(in crate::admin) fn public_router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S>
{
    Router::new()
        .route(PUBLIC_RESOURCE_PATH, get(public_resource::<S>))
        .route(CALLBACK_PATH, get(callback::<S>))
}

pub(in crate::admin) fn model_router() -> Router<crate::ApiState> {
    Router::new().route(
        MODEL_RESPONSES_PATH,
        post(model_responses).layer(DefaultBodyLimit::max(MAXIMUM_MODEL_BODY_BYTES)),
    )
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelResponsesQuery {
    client_key_id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Path))]
#[derive(Deserialize)]
struct TargetPath {
    instance_id: String,
    artifact_sha256: String,
    revision: u64,
}

impl TargetPath {
    fn into_target(self) -> PluginManagementTarget {
        PluginManagementTarget {
            instance_id: self.instance_id,
            artifact_sha256: self.artifact_sha256,
            revision: self.revision,
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = MODEL_RESPONSES_PATH, operation_id = "call_plugin_model_responses",
    params(TargetPath, ModelResponsesQuery),
    request_body(content = std::collections::BTreeMap<String, serde_json::Value>, content_type = "application/json"),
    responses((status = 200, content((std::collections::BTreeMap<String, serde_json::Value> = "application/json"), ("text/event-stream"))), (status = "default", content_type = "*/*"))
))]
async fn model_responses(
    _: AdminAuth,
    State(state): State<crate::ApiState>,
    AdminPath(path): AdminPath<TargetPath>,
    AdminQuery(query): AdminQuery<ModelResponsesQuery>,
    parts: axum::http::request::Parts,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, AdminError> {
    let body = body.map_err(super::body_error)?;
    let target = path.into_target();
    state
        .admin_services()
        .plugin_management()
        .validate_target(&target)
        .await?;
    let client_key_id = ClientApiKeyId::new(query.client_key_id)
        .map_err(|_| AdminError::invalid_field("clientKeyId"))?;
    // 推理身份由显式 Key 决定；原始 HTTP 头仍完整交给插件，原生上游自行构造认证
    let headers = parts.headers;
    let (decoded, middleware_body) =
        match decode_request_with_body(&body, &headers, MAXIMUM_MODEL_BODY_BYTES) {
            Ok(decoded) => decoded,
            Err(error) => {
                return Ok(plugin_response(protocol_error_response(
                    StatusCode::BAD_REQUEST,
                    error.protocol_body(),
                )));
            }
        };
    let service = state.data_plane().clone();
    let execution = service.execution();
    let prepared = match execution.prepare_plugin_execution(&client_key_id).await {
        Ok(prepared) => prepared,
        Err(error) => return Ok(plugin_response(gateway_error_response(&error))),
    };
    let authorization: Arc<dyn ResponseAuthorization> =
        Arc::new(PluginModelsAuthorization { state, target });
    let response = execute_prepared_generation(
        service,
        prepared,
        GenerationHttpRequest {
            peer_address: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0),
            ingress_id: parts
                .extensions
                .get::<tower_http::request_id::RequestId>()
                .cloned()
                .map(Extension),
            headers,
            input: GenerationEndpoint::Responses.input(decoded),
            middleware_body,
        },
        Some(authorization),
    )
    .await;
    Ok(plugin_response(response))
}

struct PluginModelsAuthorization {
    state: crate::ApiState,
    target: PluginManagementTarget,
}

impl ResponseAuthorization for PluginModelsAuthorization {
    fn authorize(&self) -> BoxFuture<'_, Result<(), GatewayError>> {
        Box::pin(async move {
            self.state
                .admin_services()
                .plugin_management()
                .validate_target(&self.target)
                .await
                .map_err(plugin_model_authorization_error)
        })
    }
}

fn plugin_model_authorization_error(error: gateway_admin::model::AdminError) -> GatewayError {
    let (kind, message) = match error.kind() {
        gateway_admin::model::AdminErrorKind::Unavailable
        | gateway_admin::model::AdminErrorKind::Internal => (
            GatewayErrorKind::ProviderInfrastructureUnavailable,
            "plugin model authorization is unavailable",
        ),
        _ => (
            GatewayErrorKind::PolicyDenied,
            "plugin model authorization was revoked",
        ),
    };
    GatewayError::new(kind, message)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = START_CALLBACK_PATH, operation_id = "create_plugin_management_callback_ticket",
    params(TargetPath),
    request_body = StartPluginManagementCallback,
    responses((status = 200, body = gateway_admin::model::plugins::management::PluginManagementCallbackTicket))
))]
async fn start_callback<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminPath(path): AdminPath<TargetPath>,
    AdminJson(command): AdminJson<StartPluginManagementCallback>,
) -> Result<impl IntoResponse, AdminError> {
    let target = path.into_target();
    let ticket = state
        .admin_services()
        .plugin_management()
        .start_callback(&target, command, auth.context())
        .await?;
    Ok(AdminResponse::new(StatusCode::OK, ticket))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = openapi_path(CALLBACK_PATH), operation_id = "get_plugin_management_callback",
    params(ResourcePath, ("state" = String, Query)),
    security(()),
    responses((status = 200, content_type = "*/*"), (status = "default", content_type = "*/*"))
))]
async fn callback<S: SessionState + Send + Sync>(
    State(state): State<S>,
    AdminPath(path): AdminPath<ResourcePath>,
    request: Request,
) -> Result<Response, AdminError> {
    // Axum 为 GET 路由自动提供 HEAD；预取或探测不能消耗一次性登录票据
    if request.method() != axum::http::Method::GET {
        return Err(CommonError::MethodNotAllowed.into());
    }
    let query = request.uri().query().unwrap_or_default().to_owned();
    if query.len() > 8192 {
        return Err(InputError::CallbackQueryTooLarge.into());
    }
    let mut values =
        url::form_urlencoded::parse(query.as_bytes()).filter(|(name, _)| name == "state");
    let nonce = values
        .next()
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
        .ok_or(InputError::CallbackStateRequired)?;
    let headers = encode_headers(request.headers());
    if values.next().is_some() || to_bytes(request.into_body(), 0).await.is_err() {
        return Err(InputError::InvalidCallback.into());
    }
    let result = state
        .admin_services()
        .plugin_management()
        .callback(
            &path.target(),
            &nonce,
            PluginManagementRequest {
                request_context: crate::middleware::current()
                    .and_then(|context| context.extensions.shared_request()),
                method: "GET".into(),
                path: path.path,
                query,
                content_type: None,
                headers,
                body: Vec::new(),
                request_id: uuid::Uuid::now_v7().to_string(),
            },
        )
        .await?;
    raw_response(result)
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Path))]
#[derive(Deserialize)]
struct ResourcePath {
    instance_id: String,
    artifact_sha256: String,
    revision: u64,
    /// 斜杠分隔的相对路径，每段单独编码
    path: String,
}

impl ResourcePath {
    fn target(&self) -> PluginManagementTarget {
        PluginManagementTarget {
            instance_id: self.instance_id.clone(),
            artifact_sha256: self.artifact_sha256.clone(),
            revision: self.revision,
        }
    }
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = VIEWS_PATH, operation_id = "get_plugin_management_views",
    responses((status = 200, body = Vec<gateway_admin::model::plugins::management::PluginManagementView>))
))]
async fn views<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
) -> Result<impl IntoResponse, AdminError> {
    let views = state.admin_services().plugin_management().views().await?;
    Ok(AdminResponse::new(StatusCode::OK, views))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    method(get, head, post, put, patch, delete), path = openapi_path(HANDLE_PATH), operation_id = "call_plugin_management_route",
    params(ResourcePath),
    request_body(content_type = "*/*"),
    responses((status = 200, content_type = "*/*"), (status = "default", content_type = "*/*"))
))]
async fn handle<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminPath(path): AdminPath<ResourcePath>,
    request: Request,
) -> Result<Response, AdminError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()
        .map_err(|_| InputError::InvalidContentType)?;
    let target = path.target();
    let method = request.method().as_str().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let headers = encode_headers(request.headers());
    let body = to_bytes(request.into_body(), MAXIMUM_BODY_BYTES)
        .await
        .map_err(|error| {
            if std::error::Error::source(&error)
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                CommonError::PayloadTooLarge
            } else {
                CommonError::InvalidBody
            }
        })?;
    let result = state
        .admin_services()
        .plugin_management()
        .handle(
            &target,
            PluginManagementRequest {
                request_context: crate::middleware::current()
                    .and_then(|context| context.extensions.shared_request()),
                method,
                path: path.path,
                query,
                content_type,
                headers,
                body: body.to_vec(),
                request_id: auth.context().request_id.clone(),
            },
        )
        .await?;
    raw_response(result)
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = PluginResourceData))]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceData {
    content_type: String,
    body: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceQuery {
    /// 已持有同一制品的静态资源时，只复验当前目标和全部路径
    validate_only: Option<bool>,
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = RESOURCES_PATH, operation_id = "get_plugin_management_resources",
    params(TargetPath, ResourceQuery),
    request_body = Vec<String>,
    responses((status = 200, body = Vec<ResourceData>), (status = 204))
))]
async fn resources<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminPath(path): AdminPath<TargetPath>,
    AdminQuery(query): AdminQuery<ResourceQuery>,
    AdminJson(paths): AdminJson<Vec<String>>,
) -> Result<Response, AdminError> {
    let target = path.into_target();
    let items = state
        .admin_services()
        .plugin_management()
        .resources(&target, &paths)
        .await?;
    // 内容与类型由制品摘要固定。复验仍逐项检查当前注册及总量限制。
    if query.validate_only == Some(true) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let data = items
        .into_iter()
        .map(|item| ResourceData {
            content_type: item.content_type,
            body: base64::engine::general_purpose::STANDARD.encode(item.body),
        })
        .collect::<Vec<_>>();
    Ok(AdminResponse::new(StatusCode::OK, data).into_response())
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = openapi_path(RESOURCE_PATH), operation_id = "get_plugin_management_resource",
    params(ResourcePath, ("If-None-Match" = Option<String>, Header)),
    responses((status = 200, content_type = "*/*"), (status = 304), (status = "default", content_type = "*/*"))
))]
async fn resource<S: SessionState + Send + Sync>(
    _: AdminAuth,
    State(state): State<S>,
    AdminPath(path): AdminPath<ResourcePath>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    load_resource(&state, path, false, &headers).await
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = openapi_path(PUBLIC_RESOURCE_PATH), operation_id = "get_public_plugin_resource",
    params(ResourcePath, ("If-None-Match" = Option<String>, Header)),
    security(()),
    responses((status = 200, content_type = "*/*"), (status = 304), (status = "default", content_type = "*/*"))
))]
async fn public_resource<S: SessionState + Send + Sync>(
    State(state): State<S>,
    AdminPath(path): AdminPath<ResourcePath>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    // 只分派已授予 public_resource 的不可变静态字节，不启动 handler 或继承 Cookie 权限
    load_resource(&state, path, true, &headers).await
}

async fn load_resource<S: SessionState + Send + Sync>(
    state: &S,
    path: ResourcePath,
    public: bool,
    headers: &HeaderMap,
) -> Result<Response, AdminError> {
    let result = state
        .admin_services()
        .plugin_management()
        .resource(&path.target(), &path.path, public)
        .await?;
    // 先复核会话、实例版本和资源授权；条件请求不能绕过撤销检查
    if result.status != 200 || result.body.len() > MAXIMUM_BODY_BYTES {
        return raw_response(result);
    }
    let mut digest = Sha256::new();
    digest.update(result.content_type.as_bytes());
    digest.update([0]);
    digest.update(&result.body);
    let etag: ETag = format!(
        "\"{}\"",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.finalize())
    )
    .parse()
    .map_err(|_| CommonError::UpstreamFailure)?;
    let not_modified = headers
        .typed_get::<IfNoneMatch>()
        .is_some_and(|condition| !condition.precondition_passes(&etag));
    let mut response = raw_response(result)?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response.headers_mut().typed_insert(etag);
    if not_modified {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.body_mut() = Body::empty();
    }
    Ok(response)
}

fn raw_response(result: PluginManagementResponse) -> Result<Response, AdminError> {
    if result.body.len() > MAXIMUM_BODY_BYTES || !(200..=599).contains(&result.status) {
        return Err(CommonError::UpstreamFailure.into());
    }
    let content_type =
        HeaderValue::from_str(&result.content_type).map_err(|_| CommonError::UpstreamFailure)?;
    let mut response = Response::new(Body::from(Bytes::from_owner(result.body)));
    *response.status_mut() =
        StatusCode::from_u16(result.status).map_err(|_| CommonError::UpstreamFailure)?;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(RESOURCE_CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=(), payment=()"),
    );
    // 宿主提供默认值，插件显式字段随后覆盖；保留同名多值，只验证 HTTP 语法
    headers.extend(decode_headers(result.headers).map_err(|_| CommonError::UpstreamFailure)?);
    Ok(plugin_response(response))
}

fn plugin_response(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(PLUGIN_RESPONSE_HEADER, HeaderValue::from_static("1"));
    response
}

// Axum 的 {*path} 可匹配多段，OpenAPI 以同名模板参数和分段编码说明表示。
#[cfg(feature = "openapi")]
fn openapi_path(path: &str) -> String {
    path.replace("{*path}", "{path}")
}

#[cfg(feature = "openapi")]
pub(super) fn describe_bridge(api: &mut utoipa::openapi::OpenApi) {
    // 透明转发的宿主支持方法由注册校验约束，插件自行定义请求和响应内容。
    let bridge = api
        .paths
        .paths
        .get_mut(&openapi_path(HANDLE_PATH))
        .expect("插件管理桥路径");
    for (method, operation) in [
        ("get", &mut bridge.get),
        ("head", &mut bridge.head),
        ("post", &mut bridge.post),
        ("put", &mut bridge.put),
        ("patch", &mut bridge.patch),
        ("delete", &mut bridge.delete),
    ] {
        let operation = operation.as_mut().expect("插件管理桥方法");
        operation.operation_id = Some(format!("{method}_plugin_management_route"));
        if matches!(method, "get" | "head") {
            operation.request_body = None;
        }
        if method == "head" {
            for response in operation.responses.responses.values_mut() {
                if let utoipa::openapi::RefOr::T(response) = response {
                    response.content.clear();
                }
            }
        }
    }
}
