//! 数据面客户端 Bearer 与 x-api-key 认证

use axum::{
    http::{HeaderMap, header::AUTHORIZATION},
    response::{IntoResponse, Response},
};
use gateway_core::engine::{
    authentication::ClientAuthenticationRequest, execution::AuthenticatedClient,
};
use gateway_core::error::{GatewayError, GatewayErrorKind};
use gateway_core::policy::{CodexClientKind, CodexClientVersion};
use gateway_core::routing::{ProviderKind, RuntimeSnapshot};

use super::{
    error::{
        client_version_rejection_error, gateway_error_response, missing_client_api_key_response,
        runtime_unavailable_response,
    },
    service::DataPlaneService,
};

/// 在冻结本次 HTTP 设置和插件链之前核对版本，管理修复入口保持独立
pub(crate) async fn confirm_configuration(
    axum::extract::State(execution): axum::extract::State<
        std::sync::Arc<dyn gateway_core::engine::execution::ExecutionService>,
    >,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if super::router::DataPlaneNamespace::for_path(request.uri().path()).is_some()
        && execution.confirm_configuration().await.is_err()
    {
        return runtime_unavailable_response().into_response();
    }
    next.run(request).await
}

/// Client API key 鉴权失败原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientApiKeyAuthError {
    /// 缺失 Authorization 头
    MissingAuthorization,
    /// Authorization 头不是合法的 Bearer token
    MalformedAuthorization,
    /// Bearer token 不是 client API key 格式
    InvalidKeyFormat,
    /// Key 不存在、已禁用或 wire 格式无效
    InvalidKey,
    /// RuntimeSnapshot 一致性保护暂停接收新请求
    RuntimeUnavailable,
}

/// Client API Key 鉴权或客户端准入失败
#[derive(Debug, Clone)]
pub enum ClientAccessError {
    Authentication(ClientApiKeyAuthError),
    Rejected(GatewayError),
}

impl From<ClientApiKeyAuthError> for ClientAccessError {
    fn from(error: ClientApiKeyAuthError) -> Self {
        Self::Authentication(error)
    }
}

/// 从有界请求头中识别出的客户端及其可选合法版本
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifiedCodexClient {
    kind: CodexClientKind,
    version: Option<CodexClientVersion>,
}

impl IdentifiedCodexClient {
    #[must_use]
    pub const fn kind(&self) -> CodexClientKind {
        self.kind
    }

    #[must_use]
    pub const fn version(&self) -> Option<&CodexClientVersion> {
        self.version.as_ref()
    }
}

impl ClientApiKeyAuthError {
    /// 返回可用于日志和指标的稳定失败原因
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::MissingAuthorization => "missing_authorization",
            Self::MalformedAuthorization => "malformed_authorization",
            Self::InvalidKeyFormat => "invalid_key_format",
            Self::InvalidKey => "invalid_key",
            Self::RuntimeUnavailable => "runtime_unavailable",
        }
    }
}

/// 模型入口可跨平台，未确定上游时只记录 OpenAI 的准入限制
pub(crate) async fn authenticate_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<AuthenticatedClient, ClientAccessError> {
    let request = client_authentication_request(headers, accepted)?;
    let client = service.authenticate(request).await?;
    let denial =
        provider_denial(client.snapshot(), headers).map_err(ClientAccessError::Rejected)?;
    if let Some((provider, error)) = &denial {
        let providers = client.policy().account_scope().provider_kinds();
        // GenAI 只按原生协议能力选路，不能仅因 Key 绑定了 OpenAI 就在入口拦截
        if !matches!(accepted, ClientKeyHeaders::GenAi)
            && providers.len() == 1
            && providers.contains(provider)
        {
            return Err(ClientAccessError::Rejected(error.clone()));
        }
    }
    Ok(client.with_provider_denial(denial))
}

pub(super) fn provider_denial(
    snapshot: &RuntimeSnapshot,
    headers: &HeaderMap,
) -> Result<Option<(ProviderKind, GatewayError)>, GatewayError> {
    openai_client_rejection(snapshot, headers)
        .map(|error| Ok((super::openai::provider_kind()?, error)))
        .transpose()
}

/// 固定平台的端点在解析正文、升级连接或访问原生服务前完成校验
pub(crate) async fn authenticate_provider_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
    provider: &str,
) -> Result<AuthenticatedClient, ClientAccessError> {
    let request = client_authentication_request(headers, ClientKeyHeaders::Bearer)?;
    let client = service.authenticate(request).await?;
    if provider == super::openai::PROVIDER
        && let Some(error) = openai_client_rejection(client.snapshot(), headers)
    {
        return Err(ClientAccessError::Rejected(error));
    }
    Ok(client)
}

/// Skydive 语音通话入口在开启 Codex 客户端门禁时额外接纳官方 Skydive UA，不放宽其他入口
pub(crate) async fn authenticate_openai_skydive_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<AuthenticatedClient, ClientAccessError> {
    let request = client_authentication_request(headers, accepted)?;
    let client = service.authenticate(request).await?;
    if !is_skydive_only_client(headers)
        && let Some(error) = openai_client_rejection(client.snapshot(), headers)
    {
        return Err(ClientAccessError::Rejected(error));
    }
    Ok(client)
}

fn openai_client_rejection(
    snapshot: &RuntimeSnapshot,
    headers: &HeaderMap,
) -> Option<GatewayError> {
    let versions = snapshot.min_codex_client_versions();
    let required = snapshot.settings().require_codex_client();
    if !required && versions.desktop().is_none() && versions.cli().is_none() {
        return None;
    }
    match identify_codex_client(headers) {
        Some(identified) => versions
            .enforce(identified.kind(), identified.version())
            .err()
            .map(client_version_rejection_error),
        None if required => Some(
            GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "OpenAI requests require a recognized Codex client.",
            )
            .with_client_access_error("permission_error", "codex_client_required"),
        ),
        None => None,
    }
}

/// 复用数据面入口认证计划，但不记录 Key 使用事实或执行推理准入
pub(crate) async fn verify_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<AuthenticatedClient, ClientApiKeyAuthError> {
    let request = client_authentication_request(headers, accepted)?;
    service.verify(request).await
}

/// 入口声明其认证头合同，所有形式仍进入同一 Client Key 认证链路
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientKeyHeaders {
    Bearer,
    OpenAiStatsig,
    Anthropic,
    GenAi,
}

fn client_authentication_request(
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<ClientAuthenticationRequest, ClientApiKeyAuthError> {
    let raw = if accepted == ClientKeyHeaders::OpenAiStatsig {
        statsig_authorization_header(headers)?
    } else if let Some(authorization) = headers.get(AUTHORIZATION) {
        authorization
            .to_str()
            .map_err(|_| ClientApiKeyAuthError::MalformedAuthorization)?
            .to_owned()
    } else {
        let header = match accepted {
            ClientKeyHeaders::Bearer | ClientKeyHeaders::OpenAiStatsig => None,
            ClientKeyHeaders::Anthropic => Some(gateway_protocol::anthropic::API_KEY_HEADER),
            ClientKeyHeaders::GenAi => Some(gateway_protocol::genai::API_KEY_HEADER),
        };
        let key = header
            .and_then(|name| headers.get(name))
            .ok_or(ClientApiKeyAuthError::MissingAuthorization)?;
        format!(
            "Bearer {}",
            key.to_str()
                .map_err(|_| ClientApiKeyAuthError::MalformedAuthorization)?
        )
    };
    let request = ClientAuthenticationRequest::new(raw)
        .map_err(|_| ClientApiKeyAuthError::MalformedAuthorization)?;
    let request = request.with_request_context(
        crate::middleware::current().and_then(|context| context.extensions.shared_request()),
    );
    Ok(match crate::middleware::current_settings() {
        Some(settings) => request.with_settings(settings),
        None => request,
    })
}

pub(crate) fn client_access_error_response(error: ClientAccessError) -> Response {
    match error {
        ClientAccessError::Authentication(error) => {
            log_client_api_key_auth_failure(error);
            let mut response = if error == ClientApiKeyAuthError::RuntimeUnavailable {
                runtime_unavailable_response().into_response()
            } else {
                missing_client_api_key_response().into_response()
            };
            response
                .extensions_mut()
                .insert(crate::client_error::AccessRejection(error.reason()));
            response
        }
        ClientAccessError::Rejected(error) => gateway_error_response(&error),
    }
}

/// 识别 Desktop、CLI/Core 和手机远控，仅未知客户端返回 `None`
#[must_use]
pub fn identify_codex_client(headers: &HeaderMap) -> Option<IdentifiedCodexClient> {
    const MAXIMUM_HEADER_LENGTH: usize = 4096;
    // 官方 CLI、IDE、SDK 与 App Server 的 UA 产品版本均来自所运行的 Codex Core
    const CORE_CLIENT_PRODUCTS: &[&str] = &[
        "codex_cli_rs",
        "codex-cli",
        "codex-tui",
        "codex_exec",
        "codex_vscode",
        "codex_sdk_ts",
        "codex_python_sdk",
        "codex-app-server",
        "codex-app-server-sdk",
        "codex_mcp_server",
    ];

    let ascii_header = |name: &'static str| headers.get(name).and_then(|value| value.to_str().ok());
    let raw_user_agent = ascii_header("user-agent");
    let user_agent = raw_user_agent.map(bounded_user_agent);
    let mut desktop_products = user_agent
        .into_iter()
        .flat_map(desktop_product_suffixes)
        .peekable();
    if ascii_header("originator").is_some_and(|value| value.eq_ignore_ascii_case("Codex Desktop"))
        || desktop_products.peek().is_some()
    {
        let version_header = headers.get("version");
        // 空候选也代表已提供应用版本，不能被手机远控的缺失版本规则放行
        let user_agent_version = desktop_products
            .find_map(|suffix| suffix.strip_prefix(';'))
            .and_then(|value| value.trim_start().split([')', ' ', ';', ',']).next());
        if user_agent_version.is_none()
            && let Some(ua) = raw_user_agent.filter(|ua| ua.len() <= MAXIMUM_HEADER_LENGTH)
            && let Some(client) = user_agent_client_name(ua)
        {
            // 共享 App Server 可保留 Desktop 进程名，TUI 请求的 version 头也可能重复 Core 版本
            if client.eq_ignore_ascii_case("codex-tui")
                && let Some(core) = desktop_core_version(ua)
                && version_header.is_none_or(|value| value.as_bytes() == core.as_bytes())
            {
                return Some(IdentifiedCodexClient {
                    kind: CodexClientKind::Cli,
                    version: CodexClientVersion::parse(core).ok(),
                });
            }
            if version_header.is_none() && is_chatgpt_remote_client(client) {
                return Some(IdentifiedCodexClient {
                    kind: CodexClientKind::ChatGptRemote,
                    version: None,
                });
            }
        }
        // 内置 Provider 的 version 可能重复 UA 前缀中的 Core 版本
        let header_version = version_header.and_then(|value| value.to_str().ok());
        let version = if let (Some(value), Some(app)) = (header_version, user_agent_version)
            && user_agent.and_then(desktop_core_version) == Some(value)
            && CodexClientVersion::parse(value).is_ok()
        {
            Some(app)
        } else {
            header_version.or(user_agent_version)
        };
        return Some(IdentifiedCodexClient {
            kind: CodexClientKind::Desktop,
            version: version.and_then(|value| CodexClientVersion::parse(value).ok()),
        });
    }

    let user_agent = user_agent?;
    for product in user_agent.split(product_separator) {
        let (name, version) = product
            .split_once('/')
            .map_or((product, None), |(name, version)| (name, Some(version)));
        if CORE_CLIENT_PRODUCTS
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
        {
            return Some(IdentifiedCodexClient {
                kind: CodexClientKind::Cli,
                version: version.and_then(|value| CodexClientVersion::parse(value).ok()),
            });
        }
    }
    None
}

fn statsig_authorization_header(headers: &HeaderMap) -> Result<String, ClientApiKeyAuthError> {
    let mut token = None;
    for value in headers
        .get_all(AUTHORIZATION)
        .iter()
        .chain(headers.get_all("x-openai-authorization").iter())
    {
        let current = value
            .to_str()
            .ok()
            .and_then(|raw| raw.trim().strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(ClientApiKeyAuthError::MalformedAuthorization)?;
        if token.is_some_and(|first| first != current) {
            return Err(ClientApiKeyAuthError::MalformedAuthorization);
        }
        token = Some(current);
    }
    let token = token.ok_or(ClientApiKeyAuthError::MissingAuthorization)?;
    Ok(format!("Bearer {token}"))
}

fn product_separator(character: char) -> bool {
    character.is_ascii_whitespace() || matches!(character, '(' | ')' | ';' | ',' | '[' | ']')
}

// 截断时舍弃不完整的产品名或版本，避免把前缀当成完整标识
fn bounded_user_agent(ua: &str) -> &str {
    const MAXIMUM_HEADER_LENGTH: usize = 4096;
    let Some((prefix, tail)) = ua.split_at_checked(MAXIMUM_HEADER_LENGTH) else {
        return ua;
    };
    if tail.is_empty() || tail.starts_with(product_separator) || tail.starts_with('/') {
        prefix
    } else {
        prefix.trim_end_matches(|ch| ch != '/' && !product_separator(ch))
    }
}

fn is_skydive_only_client(headers: &HeaderMap) -> bool {
    identify_codex_client(headers).is_none() && is_skydive_client(headers)
}

fn is_skydive_client(headers: &HeaderMap) -> bool {
    let Some(user_agent) = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .map(bounded_user_agent)
    else {
        return false;
    };
    user_agent.split(product_separator).any(|product| {
        let Some((name, version)) = product.split_once('/') else {
            return false;
        };
        name.eq_ignore_ascii_case("Skydive")
            && !version.is_empty()
            && version.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+' | b'_')
            })
    })
}

// Desktop 产品名本身含空格，先匹配完整名称再区分 Core 前缀和应用版本后缀
fn desktop_product_suffixes(user_agent: &str) -> impl Iterator<Item = &str> {
    const NAME: &str = "Codex Desktop";
    user_agent
        .as_bytes()
        .windows(NAME.len())
        .enumerate()
        .filter_map(|(start, name)| {
            if !name.eq_ignore_ascii_case(NAME.as_bytes())
                || (start != 0 && !user_agent[..start].ends_with(product_separator))
            {
                return None;
            }
            let suffix = &user_agent[start + NAME.len()..];
            (suffix.is_empty() || suffix.starts_with('/') || suffix.starts_with(product_separator))
                .then_some(suffix)
        })
}

fn desktop_core_version(user_agent: &str) -> Option<&str> {
    let (product, rest) = user_agent.split_once('/')?;
    let (version, _) = rest.split_once(' ')?;
    product
        .eq_ignore_ascii_case("Codex Desktop")
        .then_some(version)
}

fn user_agent_client_name(user_agent: &str) -> Option<&str> {
    let (_, suffix) = user_agent.strip_suffix(')')?.rsplit_once(" (")?;
    let (name, version) = suffix.split_once("; ")?;
    let valid_token = |value: &str| {
        !value.is_empty()
            && !value.contains(['(', ')', ';'])
            && !value.bytes().any(|byte| byte.is_ascii_whitespace())
    };
    (valid_token(name) && valid_token(version)).then_some(name)
}

fn is_chatgpt_remote_client(name: &str) -> bool {
    name.strip_prefix("codex_chatgpt_")
        .and_then(|value| value.strip_suffix("_remote"))
        .is_some_and(|platform| !platform.is_empty())
}

fn log_client_api_key_auth_failure(error: ClientApiKeyAuthError) {
    match error {
        ClientApiKeyAuthError::RuntimeUnavailable => {
            tracing::warn!(
                auth_failure = error.reason(),
                "Client API key authorization failed"
            );
        }
        _ => {
            tracing::info!(
                auth_failure = error.reason(),
                "Client API key authorization failed"
            );
        }
    }
}
