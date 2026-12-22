//! 数据面客户端 Bearer 与 x-api-key 认证

use axum::{
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
};
use gateway_core::engine::{
    authentication::ClientAuthenticationRequest, execution::AuthenticatedClient,
};
use gateway_core::policy::{ClientVersionRejection, CodexClientKind, CodexClientVersion};

use super::{
    error::{
        client_version_rejection_response, missing_client_api_key_response, openai_error_response,
        runtime_unavailable_response,
    },
    service::DataPlaneService,
};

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientAccessError {
    Authentication(ClientApiKeyAuthError),
    CodexClientRequired,
    Version(ClientVersionRejection),
}

impl From<ClientApiKeyAuthError> for ClientAccessError {
    fn from(error: ClientApiKeyAuthError) -> Self {
        Self::Authentication(error)
    }
}

impl From<ClientVersionRejection> for ClientAccessError {
    fn from(error: ClientVersionRejection) -> Self {
        Self::Version(error)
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

pub(crate) async fn authenticate_client(
    service: &DataPlaneService,
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<AuthenticatedClient, ClientAccessError> {
    let request = client_authentication_request(headers, accepted)?;
    let client = service.authenticate(request).await?;
    if let Some(identified) = identify_codex_client(headers) {
        client
            .snapshot()
            .min_codex_client_versions()
            .enforce(identified.kind(), identified.version())?;
    } else if client.snapshot().settings().require_codex_client() {
        return Err(ClientAccessError::CodexClientRequired);
    }
    Ok(client)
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
#[derive(Clone, Copy)]
pub(crate) enum ClientKeyHeaders {
    Bearer,
    Anthropic,
    GenAi,
}

fn client_authentication_request(
    headers: &HeaderMap,
    accepted: ClientKeyHeaders,
) -> Result<ClientAuthenticationRequest, ClientApiKeyAuthError> {
    let raw = if let Some(authorization) = headers.get(AUTHORIZATION) {
        authorization
            .to_str()
            .map_err(|_| ClientApiKeyAuthError::MalformedAuthorization)?
            .to_owned()
    } else {
        let header = match accepted {
            ClientKeyHeaders::Bearer => None,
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
    let code = match &error {
        ClientAccessError::Authentication(error) => error.reason(),
        ClientAccessError::CodexClientRequired => "codex_client_required",
        ClientAccessError::Version(error) if error.current().is_some() => "client_version_too_old",
        ClientAccessError::Version(_) => "client_version_unavailable",
    };
    let mut response = match error {
        ClientAccessError::Authentication(error) => {
            log_client_api_key_auth_failure(error);
            if error == ClientApiKeyAuthError::RuntimeUnavailable {
                runtime_unavailable_response().into_response()
            } else {
                missing_client_api_key_response().into_response()
            }
        }
        ClientAccessError::CodexClientRequired => openai_error_response(
            StatusCode::FORBIDDEN,
            "This gateway only allows recognized Codex clients.",
            "permission_error",
            code,
        )
        .into_response(),
        ClientAccessError::Version(error) => {
            tracing::info!(
                client = error.kind().as_str(),
                current_version = error.current().map(ToString::to_string),
                min_version = %error.min(),
                "Codex client version requirement rejected request"
            );
            client_version_rejection_response(&error).into_response()
        }
    };
    response
        .extensions_mut()
        .insert(crate::client_error::AccessRejection(code));
    response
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
    // 截断时舍弃不完整的产品名或版本，避免把前缀当成完整标识
    let user_agent = raw_user_agent.map(|ua| {
        let Some((prefix, tail)) = ua.split_at_checked(MAXIMUM_HEADER_LENGTH) else {
            return ua;
        };
        if tail.is_empty() || tail.starts_with(product_separator) || tail.starts_with('/') {
            prefix
        } else {
            prefix.trim_end_matches(|ch| ch != '/' && !product_separator(ch))
        }
    });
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
        let version = match version_header.and_then(|value| value.to_str().ok()) {
            Some(value) => CodexClientVersion::parse(value).ok(),
            None => user_agent_version.and_then(|value| CodexClientVersion::parse(value).ok()),
        };
        return Some(IdentifiedCodexClient {
            kind: CodexClientKind::Desktop,
            version,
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

fn product_separator(character: char) -> bool {
    character.is_ascii_whitespace() || matches!(character, '(' | ')' | ';' | ',' | '[' | ']')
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
