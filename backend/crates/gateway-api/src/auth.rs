//! 控制面统一登录、会话恢复与退出；身份由认证用例返回

use crate::SessionState;
use gateway_admin::model::problem::{AuthError, CommonError};
use std::{fmt, net::SocketAddr};

use axum::{
    Router,
    extract::{ConnectInfo, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use gateway_admin::model::auth::{
    AuthSession, ChangePassword, LoginCommand, LoginError, SessionSubject,
};
use serde::{Deserialize, Serialize};

use crate::{
    admin::{AdminError, AdminJson, AdminResponse},
    session,
};

const LOGIN_PATH: &str = "/api/auth/login";
const STATUS_PATH: &str = "/api/auth/status";
const REFRESH_PATH: &str = "/api/auth/refresh";
const LOGOUT_PATH: &str = "/api/auth/logout";
const PASSWORD_PATH: &str = "/api/auth/password";

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(login, session_status, refresh_session, logout, change_password))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
pub enum LoginRequest {
    Admin {
        username: Option<String>,
        password: String,
    },
    Key {
        #[serde(rename = "apiKey")]
        api_key: String,
    },
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangePasswordRequest {
    current_password: String,
    new_password: String,
}

impl fmt::Debug for ChangePasswordRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ChangePasswordRequest([REDACTED])")
    }
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Admin { username, .. } => formatter
                .debug_struct("AdminLogin")
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::Key { .. } => formatter
                .debug_struct("KeyLogin")
                .field("api_key", &"[REDACTED]")
                .finish(),
        }
    }
}

impl From<LoginRequest> for LoginCommand {
    fn from(request: LoginRequest) -> Self {
        match request {
            LoginRequest::Admin { username, password } => Self::Admin { username, password },
            LoginRequest::Key { api_key } => Self::Key { api_key },
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum SessionRole {
    Admin,
    Key,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionData {
    role: SessionRole,
    #[cfg_attr(feature = "openapi", schema(format = DateTime))]
    expires_at: String,
}

impl From<&AuthSession> for SessionData {
    fn from(session: &AuthSession) -> Self {
        Self {
            role: match session.subject {
                SessionSubject::Admin { .. } => SessionRole::Admin,
                SessionSubject::Key { .. } => SessionRole::Key,
            },
            expires_at: session.expires_at.to_rfc3339(),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
struct SessionStatusData {
    authenticated: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    session: Option<SessionData>,
}

pub(crate) fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(LOGIN_PATH, post(login::<S>))
        .route(STATUS_PATH, get(session_status::<S>))
        .route(REFRESH_PATH, post(refresh_session::<S>))
        .route(LOGOUT_PATH, post(logout::<S>))
        .route(PASSWORD_PATH, post(change_password::<S>))
        .route("/api/auth", any(not_found))
        .route("/api/auth/{*path}", any(not_found))
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::map_response(crate::no_store))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = LOGIN_PATH, security(()), request_body = LoginRequest,
    responses((status = 200, body = SessionData))
))]
async fn login<S>(
    State(state): State<S>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AdminJson(payload): AdminJson<LoginRequest>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    let result = state
        .admin_services()
        .auth()
        .login(
            payload.into(),
            peer.ip(),
            session::refresh_value(&headers)
                .or_else(|| session::value(&headers))
                .as_deref(),
        )
        .await
        .map_err(map_login_error)?;
    set_session_cookie(
        AdminResponse::new(StatusCode::OK, SessionData::from(&result.session)).into_response(),
        &headers,
        &result,
    )
}

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = STATUS_PATH, security((), ("session" = [])),
    responses((status = 200, body = SessionStatusData))
))]
async fn session_status<S>(
    State(state): State<S>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let session = state
        .admin_services()
        .auth()
        .session(session::value(&headers).as_deref())
        .await?;
    Ok(session_response(session.as_ref()))
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = REFRESH_PATH, security((), ("refresh" = []), ("session" = [])),
    responses((status = 200, body = SessionStatusData))
))]
async fn refresh_session<S>(
    State(state): State<S>,
    headers: HeaderMap,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    let grant = state
        .admin_services()
        .auth()
        .renew_session(
            session::refresh_value(&headers).as_deref(),
            session::value(&headers).as_deref(),
        )
        .await?;
    let response = session_response(grant.as_ref().map(|grant| &grant.session));
    if let Some(grant) = grant {
        return set_session_cookie(response, &headers, &grant);
    }
    // 失效响应不清 Cookie，避免晚到的请求覆盖另一个标签页刚建立的会话
    Ok(response)
}

fn session_response(session: Option<&AuthSession>) -> Response {
    AdminResponse::new(
        StatusCode::OK,
        SessionStatusData {
            authenticated: session.is_some(),
            session: session.map(SessionData::from),
        },
    )
    .into_response()
}

fn set_session_cookie(
    mut response: Response,
    headers: &HeaderMap,
    grant: &gateway_admin::model::auth::SessionGrant,
) -> Result<Response, AdminError> {
    append_cookie(
        &mut response,
        headers,
        session::NAME,
        &grant.session_id,
        Some(grant.session.expires_at),
    )?;
    append_cookie(
        &mut response,
        headers,
        session::REFRESH_NAME,
        grant.refresh_token.as_deref().unwrap_or_default(),
        grant
            .session
            .renewal
            .as_ref()
            .map(|renewal| renewal.expires_at),
    )?;
    Ok(response)
}

fn append_cookie(
    response: &mut Response,
    headers: &HeaderMap,
    name: &str,
    value: &str,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), AdminError> {
    let attributes = session::attributes(headers);
    let path = if name == session::REFRESH_NAME {
        "/api/auth"
    } else {
        "/"
    };
    let lifetime = expires_at.map_or_else(
        || "Max-Age=0".to_owned(),
        |expiry| {
            format!(
                "Max-Age={}; Expires={}",
                expiry
                    .signed_duration_since(chrono::Utc::now())
                    .num_seconds()
                    .max(1),
                expiry.format("%a, %d %b %Y %H:%M:%S GMT")
            )
        },
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{name}={value}; Path={path}; {attributes}; {lifetime}"
        ))
        .map_err(|_| CommonError::Internal)?,
    );
    Ok(())
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = LOGOUT_PATH, security((), ("refresh" = []), ("session" = [])),
    responses((status = 204))
))]
async fn logout<S>(State(state): State<S>, headers: HeaderMap) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    if let Some(session_id) = session::refresh_value(&headers).or_else(|| session::value(&headers))
    {
        state.admin_services().auth().logout(&session_id).await?;
    }
    let response = StatusCode::NO_CONTENT.into_response();
    clear_session_cookie(response, &headers)
}

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PASSWORD_PATH, security(("session" = [])), request_body = ChangePasswordRequest,
    responses((status = 204))
))]
async fn change_password<S>(
    State(state): State<S>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    AdminJson(payload): AdminJson<ChangePasswordRequest>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    state
        .admin_services()
        .auth()
        .change_password(
            session::value(&headers).as_deref(),
            ChangePassword {
                current_password: payload.current_password,
                new_password: payload.new_password,
            },
            peer.ip(),
        )
        .await?;
    let response = StatusCode::NO_CONTENT.into_response();
    clear_session_cookie(response, &headers)
}

fn clear_session_cookie(
    mut response: Response,
    headers: &HeaderMap,
) -> Result<Response, AdminError> {
    for name in [session::NAME, session::REFRESH_NAME] {
        append_cookie(&mut response, headers, name, "", None)?;
    }
    Ok(response)
}

fn map_login_error(error: LoginError) -> AdminError {
    match error {
        LoginError::InvalidCredentials => AuthError::InvalidCredentials.into(),
        LoginError::TooManyAttempts {
            retry_after_seconds,
        } => AuthError::LoginRateLimited {
            seconds: retry_after_seconds,
        }
        .into(),
        LoginError::Unavailable => CommonError::ServiceUnavailable.into(),
    }
}

async fn method_not_allowed() -> AdminError {
    CommonError::MethodNotAllowed.into()
}
async fn not_found() -> AdminError {
    CommonError::RouteNotFound.into()
}
