//! xAI 官方目录与 API Key 目录的请求、传输和安全快照

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;

use gateway_core::routing::UpstreamModelId;
use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;
use zeroize::Zeroizing;

use crate::{GrokHeader, SecretValue, XaiWireProfileState};

/// 官方 Grok CLI proxy 模型目录 URL
pub const GROK_MODEL_CATALOG_URL: &str = "https://cli-chat-proxy.grok.com/v1/models";
/// 官方 Grok Build credits/billing URL
pub const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
/// 官方实时订阅查询 URL；额度响应本身不提供套餐事实
pub const GROK_SUBSCRIPTION_URL: &str =
    "https://cli-chat-proxy.grok.com/v1/user?include=subscription";
/// 单次 Grok 模型目录响应允许的最大字节数
pub const MAX_GROK_MODEL_CATALOG_BYTES: usize = 1024 * 1024;
/// 单次 Grok billing 响应允许的最大字节数
pub const MAX_GROK_BILLING_BYTES: usize = 512 * 1024;

pub(crate) const MAX_CATALOG_MODELS: usize = 2_048;
const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
const MAX_ETAG_BYTES: usize = 256;
const SUBSCRIPTION_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 构造模型目录 OAuth session 失败
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrokModelCatalogSessionError {
    /// OAuth、身份或兼容版本无法安全写入 HTTP header
    #[error("Grok model catalog OAuth session contains invalid header data")]
    InvalidHeaderData,
}

/// 一次模型目录请求使用的账号认证和端点
#[derive(Clone)]
pub struct GrokModelCatalogSession {
    access_token: SecretValue,
    user_id: Option<SecretValue>,
    email: Option<SecretValue>,
    wire_profile: XaiWireProfileState,
    outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    api_base_url: Option<Url>,
}

impl GrokModelCatalogSession {
    /// 创建仅用于官方 CLI proxy 的 OAuth session
    ///
    /// # Errors
    ///
    /// 任一 header 值为空、过长或含非可见 ASCII 时返回错误
    pub fn new(
        access_token: SecretValue,
        user_id: SecretValue,
        email: Option<SecretValue>,
        wire_profile: XaiWireProfileState,
    ) -> Result<Self, GrokModelCatalogSessionError> {
        if !valid_secret_header(&access_token, 64 * 1024)
            || !valid_secret_header(&user_id, 1_024)
            || email
                .as_ref()
                .is_some_and(|value| !valid_secret_header(value, 1_024))
        {
            return Err(GrokModelCatalogSessionError::InvalidHeaderData);
        }
        Ok(Self {
            access_token,
            user_id: Some(user_id),
            email,
            wire_profile,
            outbound_proxy: None,
            api_base_url: None,
        })
    }

    pub(crate) fn api_key(
        api_key: SecretValue,
        base_url: Url,
        wire_profile: XaiWireProfileState,
    ) -> Result<Self, GrokModelCatalogSessionError> {
        if !valid_secret_header(&api_key, 16 * 1024) {
            return Err(GrokModelCatalogSessionError::InvalidHeaderData);
        }
        Ok(Self {
            access_token: api_key,
            user_id: None,
            email: None,
            wire_profile,
            outbound_proxy: None,
            api_base_url: Some(base_url),
        })
    }

    #[must_use]
    pub fn with_outbound_proxy(
        mut self,
        proxy: Option<gateway_core::account::OutboundProxy>,
    ) -> Self {
        self.outbound_proxy = proxy;
        self
    }
}

impl fmt::Debug for GrokModelCatalogSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokModelCatalogSession")
            .field("access_token", &"[REDACTED]")
            .field("user_id", &"[REDACTED]")
            .field("email", &self.email.as_ref().map(|_| "[REDACTED]"))
            .field("wire_profile", &self.wire_profile)
            .finish()
    }
}

/// 交给单次 GET transport 的完整模型目录请求
#[derive(Debug)]
pub struct GrokModelCatalogRequest {
    pub(crate) api_base_url: Option<Url>,
    endpoint: Url,
    headers: Vec<GrokHeader>,
    pub(crate) outbound_proxy: Option<gateway_core::account::OutboundProxy>,
}

impl GrokModelCatalogRequest {
    fn from_session(session: &GrokModelCatalogSession) -> Result<Self, GrokModelCatalogError> {
        if let Some(base_url) = &session.api_base_url {
            return Ok(Self {
                endpoint: super::config::api_endpoint(base_url, "models"),
                api_base_url: Some(base_url.clone()),
                outbound_proxy: session.outbound_proxy.clone(),
                headers: vec![
                    GrokHeader::sensitive(
                        "authorization",
                        SecretValue::new(format!("Bearer {}", session.access_token.expose())),
                    ),
                    GrokHeader::public("accept", "application/json"),
                ],
            });
        }
        let endpoint = Url::parse(GROK_MODEL_CATALOG_URL)
            .map_err(|_| GrokModelCatalogError::InvalidRequest)?;
        let mut headers = vec![
            GrokHeader::sensitive(
                "authorization",
                SecretValue::new(format!("Bearer {}", session.access_token.expose())),
            ),
            GrokHeader::public("X-XAI-Token-Auth", "xai-grok-cli"),
            GrokHeader::sensitive(
                "x-userid",
                session
                    .user_id
                    .clone()
                    .ok_or(GrokModelCatalogError::InvalidRequest)?,
            ),
            GrokHeader::public(
                "x-grok-client-version",
                session.wire_profile.client_version(),
            ),
            GrokHeader::public("x-grok-client-mode", session.wire_profile.client_mode()),
            GrokHeader::public("user-agent", session.wire_profile.user_agent()),
            GrokHeader::public("accept", "application/json"),
        ];
        if let Some(email) = &session.email {
            headers.push(GrokHeader::sensitive("x-email", email.clone()));
        }
        Ok(Self {
            endpoint,
            headers,
            outbound_proxy: session.outbound_proxy.clone(),
            api_base_url: None,
        })
    }

    /// 返回账号实际使用的模型目录 URL
    #[must_use]
    pub const fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// 返回账号认证所需的 header；敏感值保留类型标记
    #[must_use]
    pub fn headers(&self) -> &[GrokHeader] {
        &self.headers
    }
}

/// 单次成功 GET 的有界原始响应
pub struct GrokModelCatalogTransportResponse {
    body: Zeroizing<Vec<u8>>,
    etag: Option<String>,
}

impl GrokModelCatalogTransportResponse {
    /// 创建 transport 响应；上层仍会重复执行字节和 ETag 校验
    #[must_use]
    pub fn new(body: impl Into<Vec<u8>>, etag: Option<String>) -> Self {
        Self {
            body: Zeroizing::new(body.into()),
            etag,
        }
    }

    fn body(&self) -> &[u8] {
        &self.body
    }

    fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }
}

impl fmt::Debug for GrokModelCatalogTransportResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokModelCatalogTransportResponse")
            .field("body", &"[REDACTED]")
            .field("body_len", &self.body.len())
            .field("etag", &self.etag.as_ref().map(|_| "[UNVALIDATED]"))
            .finish()
    }
}

/// 模型目录 GET transport 失败类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokModelCatalogTransportErrorKind {
    /// URL、header 或响应协议不合法
    Protocol,
    /// OAuth access token 被拒绝
    Unauthorized,
    /// OAuth session 没有目录权限
    PermissionDenied,
    /// 官方 proxy 限流
    RateLimited,
    /// 请求超时
    Timeout,
    /// 网络或 TLS 失败
    Transport,
    /// 官方 proxy 暂不可用
    Unavailable,
}

/// 不携带上游正文的模型目录 transport 错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Grok model catalog transport failed: {kind:?}")]
pub struct GrokModelCatalogTransportError {
    kind: GrokModelCatalogTransportErrorKind,
    status: Option<u16>,
}

impl GrokModelCatalogTransportError {
    /// 创建未附带 HTTP 状态的失败
    #[must_use]
    pub const fn new(kind: GrokModelCatalogTransportErrorKind) -> Self {
        Self { kind, status: None }
    }

    /// 附加合法 HTTP 状态码
    #[must_use]
    pub fn with_status(mut self, status: u16) -> Self {
        if (100..=599).contains(&status) {
            self.status = Some(status);
        }
        self
    }

    /// 返回稳定失败分类
    #[must_use]
    pub const fn kind(&self) -> GrokModelCatalogTransportErrorKind {
        self.kind
    }

    /// 返回可公开 HTTP 状态
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        self.status
    }
}

/// 模型目录 transport future
pub type GrokModelCatalogTransportFuture<'a> = Pin<
    Box<
        dyn Future<
                Output = Result<GrokModelCatalogTransportResponse, GrokModelCatalogTransportError>,
            > + Send
            + 'a,
    >,
>;

/// 只执行一次固定官方 GET 的模型目录 transport port
pub trait GrokModelCatalogTransport: Send + Sync {
    /// 发送一次请求；实现不得重试、改用 API Key 或跟随 redirect
    fn execute(&self, request: GrokModelCatalogRequest) -> GrokModelCatalogTransportFuture<'_>;
}

/// 交给单次官方计费或订阅 GET transport 的完整请求
#[derive(Debug)]
pub struct GrokBillingRequest {
    endpoint: Url,
    headers: Vec<GrokHeader>,
    pub(crate) outbound_proxy: Option<gateway_core::account::OutboundProxy>,
}

impl GrokBillingRequest {
    fn from_session(session: &GrokModelCatalogSession) -> Result<Self, GrokBillingError> {
        Self::for_endpoint(session, GROK_BILLING_URL)
    }

    fn for_endpoint(
        session: &GrokModelCatalogSession,
        endpoint: &str,
    ) -> Result<Self, GrokBillingError> {
        let endpoint = Url::parse(endpoint).map_err(|_| GrokBillingError::InvalidRequest)?;
        let mut headers = vec![
            GrokHeader::sensitive(
                "authorization",
                SecretValue::new(format!("Bearer {}", session.access_token.expose())),
            ),
            GrokHeader::public("X-XAI-Token-Auth", "xai-grok-cli"),
            GrokHeader::sensitive(
                "x-userid",
                session
                    .user_id
                    .clone()
                    .ok_or(GrokBillingError::InvalidRequest)?,
            ),
            GrokHeader::public(
                "x-grok-client-version",
                session.wire_profile.client_version(),
            ),
            GrokHeader::public("x-grok-client-mode", session.wire_profile.client_mode()),
            GrokHeader::public("user-agent", session.wire_profile.user_agent()),
            GrokHeader::public("accept", "application/json"),
        ];
        if let Some(email) = &session.email {
            headers.push(GrokHeader::sensitive("x-email", email.clone()));
        }
        Ok(Self {
            endpoint,
            headers,
            outbound_proxy: session.outbound_proxy.clone(),
        })
    }

    /// 返回固定官方计费或订阅 URL
    #[must_use]
    pub const fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// 返回官方 OAuth/session headers；敏感值保留类型标记
    #[must_use]
    pub fn headers(&self) -> &[GrokHeader] {
        &self.headers
    }
}

/// 单次成功 billing GET 的有界原始响应
pub struct GrokBillingTransportResponse {
    body: Zeroizing<Vec<u8>>,
}

impl GrokBillingTransportResponse {
    #[must_use]
    pub fn new(body: impl Into<Vec<u8>>) -> Self {
        Self {
            body: Zeroizing::new(body.into()),
        }
    }

    fn body(&self) -> &[u8] {
        &self.body
    }
}

impl fmt::Debug for GrokBillingTransportResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokBillingTransportResponse")
            .field("body", &"[REDACTED]")
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Billing transport 的稳定失败分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokBillingTransportErrorKind {
    Protocol,
    Unauthorized,
    PermissionDenied,
    RateLimited,
    Timeout,
    Transport,
    Unavailable,
}

/// 不携带上游正文的 billing transport 错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Grok billing transport failed: {kind:?}")]
pub struct GrokBillingTransportError {
    kind: GrokBillingTransportErrorKind,
    status: Option<u16>,
}

impl GrokBillingTransportError {
    #[must_use]
    pub const fn new(kind: GrokBillingTransportErrorKind) -> Self {
        Self { kind, status: None }
    }

    #[must_use]
    pub fn with_status(mut self, status: u16) -> Self {
        if (100..=599).contains(&status) {
            self.status = Some(status);
        }
        self
    }

    #[must_use]
    pub const fn kind(&self) -> GrokBillingTransportErrorKind {
        self.kind
    }

    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        self.status
    }
}

/// 计费 transport 的 future
pub type GrokBillingTransportFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<GrokBillingTransportResponse, GrokBillingTransportError>>
            + Send
            + 'a,
    >,
>;

/// 只执行一次固定官方 billing GET 的 transport port
pub trait GrokBillingTransport: Send + Sync {
    /// 实现不得重试、改用 API Key 或跟随 redirect
    fn execute(&self, request: GrokBillingRequest) -> GrokBillingTransportFuture<'_>;
}

/// 已验证但仍由 xAI Provider 独占解释的动态 billing JSON
#[derive(Clone, PartialEq)]
pub struct GrokBillingSnapshot {
    document: Map<String, Value>,
}

impl GrokBillingSnapshot {
    #[must_use]
    pub const fn document(&self) -> &Map<String, Value> {
        &self.document
    }

    #[must_use]
    pub fn into_document(self) -> Map<String, Value> {
        self.document
    }
}

impl fmt::Debug for GrokBillingSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokBillingSnapshot")
            .field("keys", &self.document.keys().collect::<Vec<_>>())
            .field("values", &"<provider-owned>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrokBillingError {
    #[error("Grok billing request is invalid")]
    InvalidRequest,
    #[error("Grok billing transport failed")]
    Transport,
    #[error("Grok billing response exceeds the byte limit")]
    ResponseTooLarge,
    #[error("Grok billing response is invalid")]
    InvalidWire,
}

/// 有界官方 billing client
#[derive(Clone)]
pub struct GrokBillingClient {
    transport: Arc<dyn GrokBillingTransport>,
}

impl GrokBillingClient {
    #[must_use]
    pub fn new(transport: Arc<dyn GrokBillingTransport>) -> Self {
        Self { transport }
    }

    pub async fn fetch(
        &self,
        session: &GrokModelCatalogSession,
    ) -> Result<GrokBillingSnapshot, GrokBillingError> {
        let request = GrokBillingRequest::from_session(session)?;
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|_| GrokBillingError::Transport)?;
        parse_grok_billing(response.body())
    }

    /// 查询实时订阅，只返回套餐事实，不保存用户资料
    pub async fn fetch_subscription(
        &self,
        session: &GrokModelCatalogSession,
    ) -> Result<Option<String>, GrokBillingError> {
        let request = GrokBillingRequest::for_endpoint(session, GROK_SUBSCRIPTION_URL)?;
        let response = tokio::time::timeout(
            SUBSCRIPTION_REQUEST_TIMEOUT,
            self.transport.execute(request),
        )
        .await
        .map_err(|_| GrokBillingError::Transport)?
        .map_err(|_| GrokBillingError::Transport)?;
        parse_subscription_tier(response.body())
    }
}

fn parse_subscription_tier(body: &[u8]) -> Result<Option<String>, GrokBillingError> {
    if body.len() > MAX_GROK_BILLING_BYTES {
        return Err(GrokBillingError::ResponseTooLarge);
    }
    let document: Map<String, Value> =
        serde_json::from_slice(body).map_err(|_| GrokBillingError::InvalidWire)?;
    let user_id = document
        .get("userId")
        .ok_or(GrokBillingError::InvalidWire)?;
    validate_dynamic_text(user_id, 1_024)?;
    if user_id.as_str().is_none_or(|value| value.trim().is_empty()) {
        return Err(GrokBillingError::InvalidWire);
    }
    match document.get("subscriptionTier") {
        Some(value @ Value::String(tier)) => {
            validate_dynamic_text(value, 512)?;
            let tier = tier.trim();
            Ok((!tier.is_empty()).then(|| tier.to_owned()))
        }
        // 官方仅在存在有效付费订阅时返回套餐名；缺字段或团队身份不能推断为 Free
        Some(Value::Null)
            if document.get("principalType").and_then(Value::as_str) == Some("User")
                && document.get("teamId") == Some(&Value::Null)
                && document.get("organizationId") == Some(&Value::Null) =>
        {
            Ok(Some("Free".to_owned()))
        }
        None | Some(Value::Null) => Ok(None),
        _ => Err(GrokBillingError::InvalidWire),
    }
}

impl fmt::Debug for GrokBillingClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokBillingClient")
            .field("transport", &"[BILLING_TRANSPORT]")
            .finish()
    }
}

/// 验证已限长的动态 billing document，同时保留 Provider 后续新增字段
pub fn parse_grok_billing(body: &[u8]) -> Result<GrokBillingSnapshot, GrokBillingError> {
    if body.len() > MAX_GROK_BILLING_BYTES {
        return Err(GrokBillingError::ResponseTooLarge);
    }
    let Value::Object(document) =
        serde_json::from_slice::<Value>(body).map_err(|_| GrokBillingError::InvalidWire)?
    else {
        return Err(GrokBillingError::InvalidWire);
    };
    validate_optional_billing_fields(&document)?;
    Ok(GrokBillingSnapshot { document })
}

fn validate_optional_billing_fields(document: &Map<String, Value>) -> Result<(), GrokBillingError> {
    if let Some(value) = document.get("config") {
        match value {
            Value::Null => {}
            Value::Object(config) => validate_billing_config(config)?,
            _ => return Err(GrokBillingError::InvalidWire),
        }
    }
    if document
        .get("onDemandEnabled")
        .is_some_and(|value| !value.is_null() && !value.is_boolean())
    {
        return Err(GrokBillingError::InvalidWire);
    }
    if let Some(value) = document.get("subscriptionTier")
        && !value.is_null()
    {
        validate_dynamic_text(value, 512)?;
    }
    Ok(())
}

fn validate_billing_config(config: &Map<String, Value>) -> Result<(), GrokBillingError> {
    if let Some(percent) = config.get("creditUsagePercent")
        && !percent.is_null()
    {
        let percent = percent.as_f64().filter(|value| value.is_finite());
        if !matches!(percent, Some(value) if (0.0..=100.0).contains(&value)) {
            return Err(GrokBillingError::InvalidWire);
        }
    }
    for field in ["onDemandCap", "onDemandUsed", "prepaidBalance"] {
        if let Some(value) = config.get(field)
            && !value.is_null()
        {
            // 预付余额使用带符号的账本金额，限额和已使用量仍须非负
            validate_cent(value, field == "prepaidBalance")?;
        }
    }
    if let Some(period) = config.get("currentPeriod")
        && !period.is_null()
    {
        let Value::Object(period) = period else {
            return Err(GrokBillingError::InvalidWire);
        };
        for field in ["type", "start", "end"] {
            if let Some(value) = period.get(field)
                && !value.is_null()
            {
                validate_dynamic_text(value, 256)?;
            }
        }
    }
    if let Some(history) = config.get("history")
        && !history.is_null()
    {
        let Value::Array(history) = history else {
            return Err(GrokBillingError::InvalidWire);
        };
        if history.len() > 120 || history.iter().any(|value| !value.is_object()) {
            return Err(GrokBillingError::InvalidWire);
        }
    }
    Ok(())
}

fn validate_cent(value: &Value, allow_negative: bool) -> Result<(), GrokBillingError> {
    let Value::Object(cent) = value else {
        return Err(GrokBillingError::InvalidWire);
    };
    if let Some(value) = cent.get("val")
        && value
            .as_i64()
            .is_none_or(|value| !allow_negative && value < 0)
    {
        return Err(GrokBillingError::InvalidWire);
    }
    Ok(())
}

fn validate_dynamic_text(value: &Value, max_bytes: usize) -> Result<(), GrokBillingError> {
    let Some(value) = value.as_str() else {
        return Err(GrokBillingError::InvalidWire);
    };
    if value.len() > max_bytes || value.chars().any(char::is_control) {
        return Err(GrokBillingError::InvalidWire);
    }
    Ok(())
}

/// 上游目录对一项能力给出的明确证据
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrokCatalogCapabilityEvidence {
    /// 上游明确声明原生支持
    DeclaredNative,
    /// 上游明确声明不支持
    DeclaredUnsupported,
    /// 上游没有提供可依赖的声明
    Unknown,
}

impl GrokCatalogCapabilityEvidence {
    fn from_wire(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::DeclaredNative,
            Some(false) => Self::DeclaredUnsupported,
            None => Self::Unknown,
        }
    }
}

/// Grok 官方目录声明的 API backend
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokCatalogApiBackend {
    /// OpenAI Responses wire
    Responses,
    /// OpenAI Chat Completions wire
    ChatCompletions,
    /// Anthropic Messages wire
    Messages,
    /// 上游新增、当前 adapter 尚未识别的 backend
    #[serde(other)]
    Unknown,
}

/// Grok 官方目录允许声明的 reasoning effort
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrokCatalogReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    /// 上游新增、当前 adapter 尚未识别的 effort；不进入能力投影
    #[serde(other)]
    Unknown,
}

impl GrokCatalogReasoningEffort {
    /// 返回 Responses API 使用的规范值
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Unknown => "unknown",
        }
    }
}

/// Grok 目录中允许进入控制面的能力证据
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GrokCatalogCapabilities {
    responses_api: GrokCatalogCapabilityEvidence,
    reasoning_effort: GrokCatalogCapabilityEvidence,
    reasoning_efforts: Vec<GrokCatalogReasoningEffort>,
    default_reasoning_effort: Option<GrokCatalogReasoningEffort>,
    backend_search: GrokCatalogCapabilityEvidence,
    streaming_tool_calls: GrokCatalogCapabilityEvidence,
    api_backend: Option<GrokCatalogApiBackend>,
}

impl GrokCatalogCapabilities {
    /// 返回 Responses API 支持证据
    #[must_use]
    pub const fn responses_api(&self) -> GrokCatalogCapabilityEvidence {
        self.responses_api
    }

    /// 返回 reasoning effort 支持证据
    #[must_use]
    pub const fn reasoning_effort(&self) -> GrokCatalogCapabilityEvidence {
        self.reasoning_effort
    }

    /// 返回上游声明的可选 reasoning effort，顺序与目录一致
    #[must_use]
    pub fn reasoning_efforts(&self) -> &[GrokCatalogReasoningEffort] {
        &self.reasoning_efforts
    }

    /// 返回上游声明或菜单推导出的默认 reasoning effort
    #[must_use]
    pub const fn default_reasoning_effort(&self) -> Option<GrokCatalogReasoningEffort> {
        self.default_reasoning_effort
    }

    /// 返回后端 search 支持证据
    #[must_use]
    pub const fn backend_search(&self) -> GrokCatalogCapabilityEvidence {
        self.backend_search
    }

    /// 返回流式工具调用支持证据
    #[must_use]
    pub const fn streaming_tool_calls(&self) -> GrokCatalogCapabilityEvidence {
        self.streaming_tool_calls
    }

    /// 返回上游明确声明的 API backend
    #[must_use]
    pub const fn api_backend(&self) -> Option<GrokCatalogApiBackend> {
        self.api_backend
    }
}

/// Grok 目录中明确声明的模型限制
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GrokCatalogLimits {
    context_window_tokens: Option<NonZeroU64>,
    max_context_window_tokens: Option<NonZeroU64>,
    max_output_tokens: Option<NonZeroU64>,
}

impl GrokCatalogLimits {
    /// 返回明确上下文窗口；缺失表示未知
    #[must_use]
    pub const fn context_window_tokens(&self) -> Option<NonZeroU64> {
        self.context_window_tokens
    }

    /// 返回目录默认窗口与可选窗口中的最大值；缺失表示未知
    #[must_use]
    pub const fn max_context_window_tokens(&self) -> Option<NonZeroU64> {
        self.max_context_window_tokens
    }

    /// 返回明确最大输出 token；缺失表示未知
    #[must_use]
    pub const fn max_output_tokens(&self) -> Option<NonZeroU64> {
        self.max_output_tokens
    }
}

/// Grok 目录中允许持久化的原始元数据白名单
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GrokCatalogMetadata {
    catalog_entry_id: Option<String>,
    description: Option<String>,
    hidden: Option<bool>,
}

impl GrokCatalogMetadata {
    /// 返回目录自身的稳定 entry ID；它不替代实际请求模型
    #[must_use]
    pub fn catalog_entry_id(&self) -> Option<&str> {
        self.catalog_entry_id.as_deref()
    }

    /// 返回安全说明文本
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// 返回上游明确隐藏标记
    #[must_use]
    pub const fn hidden(&self) -> Option<bool> {
        self.hidden
    }
}

/// 一个已完整校验的 Grok 真实模型
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GrokCatalogModel {
    request_model: UpstreamModelId,
    display_name: Option<String>,
    capabilities: GrokCatalogCapabilities,
    limits: GrokCatalogLimits,
    metadata: GrokCatalogMetadata,
}

impl GrokCatalogModel {
    /// 独立中转的目录不能继承另一个账号才声明的能力，分歧回到上游验证
    pub(crate) fn merge_independent_catalog(&mut self, other: &Self) {
        fn agree<T: PartialEq>(left: &mut Option<T>, right: &Option<T>) {
            if left != right {
                *left = None;
            }
        }
        fn evidence(
            left: &mut GrokCatalogCapabilityEvidence,
            right: GrokCatalogCapabilityEvidence,
        ) {
            if *left != right {
                *left = GrokCatalogCapabilityEvidence::Unknown;
            }
        }
        agree(&mut self.display_name, &other.display_name);
        agree(
            &mut self.metadata.catalog_entry_id,
            &other.metadata.catalog_entry_id,
        );
        agree(&mut self.metadata.description, &other.metadata.description);
        agree(&mut self.metadata.hidden, &other.metadata.hidden);
        agree(
            &mut self.limits.context_window_tokens,
            &other.limits.context_window_tokens,
        );
        agree(
            &mut self.limits.max_context_window_tokens,
            &other.limits.max_context_window_tokens,
        );
        agree(
            &mut self.limits.max_output_tokens,
            &other.limits.max_output_tokens,
        );
        let capabilities = &mut self.capabilities;
        let other = &other.capabilities;
        evidence(&mut capabilities.responses_api, other.responses_api);
        evidence(&mut capabilities.reasoning_effort, other.reasoning_effort);
        evidence(&mut capabilities.backend_search, other.backend_search);
        evidence(
            &mut capabilities.streaming_tool_calls,
            other.streaming_tool_calls,
        );
        agree(&mut capabilities.api_backend, &other.api_backend);
        agree(
            &mut capabilities.default_reasoning_effort,
            &other.default_reasoning_effort,
        );
        if capabilities.reasoning_efforts != other.reasoning_efforts {
            capabilities.reasoning_efforts.clear();
            capabilities.default_reasoning_effort = None;
        }
    }

    /// 返回实际写入上游请求的模型 slug
    #[must_use]
    pub const fn request_model(&self) -> &UpstreamModelId {
        &self.request_model
    }

    /// 返回上游明确提供的展示名；不从 slug 猜测
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// 返回能力证据
    #[must_use]
    pub const fn capabilities(&self) -> &GrokCatalogCapabilities {
        &self.capabilities
    }

    /// 返回明确限制
    #[must_use]
    pub const fn limits(&self) -> &GrokCatalogLimits {
        &self.limits
    }

    /// 返回白名单元数据
    #[must_use]
    pub const fn metadata(&self) -> &GrokCatalogMetadata {
        &self.metadata
    }
}

/// 一次完整成功的 Grok 远端模型快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokModelCatalogSnapshot {
    models: Vec<GrokCatalogModel>,
    etag: Option<String>,
}

impl GrokModelCatalogSnapshot {
    /// 返回本轮全部模型
    #[must_use]
    pub fn models(&self) -> &[GrokCatalogModel] {
        &self.models
    }

    /// 返回经过语法和长度白名单校验的 HTTP ETag
    #[must_use]
    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }
}

/// 模型目录请求或完整快照失败
#[derive(Debug, thiserror::Error)]
pub enum GrokModelCatalogError {
    /// 固定官方请求无法构造
    #[error("Grok model catalog request is invalid")]
    InvalidRequest,
    /// 单次 transport 失败
    #[error(transparent)]
    Transport(#[from] GrokModelCatalogTransportError),
    /// 响应超过硬上限
    #[error("Grok model catalog response exceeds the byte limit")]
    ResponseTooLarge,
    /// 顶层不是唯一受支持的 `{data:[...]}` wire
    #[error("Grok model catalog response violates the official wire contract")]
    InvalidWire,
    /// 目录没有任何模型
    #[error("Grok model catalog snapshot is empty")]
    EmptySnapshot,
    /// 目录模型数量超过安全上限
    #[error("Grok model catalog contains too many models")]
    TooManyModels,
    /// 实际请求模型 slug 不合法
    #[error("Grok model catalog contains an invalid request model slug")]
    InvalidModelSlug,
    /// 同一实际请求模型重复出现
    #[error("Grok model catalog contains a duplicate request model slug")]
    DuplicateModelSlug,
    /// 展示或白名单元数据不合法
    #[error("Grok model catalog contains invalid public metadata")]
    InvalidMetadata,
    /// 模型限制不是明确的正整数
    #[error("Grok model catalog contains invalid model limits")]
    InvalidLimits,
    /// ETag 不属于允许持久化的安全格式
    #[error("Grok model catalog ETag is invalid")]
    InvalidEtag,
}

/// 仅负责编排一次严格 transport 与快照解析的目录 client
pub struct GrokModelCatalogClient {
    transport: Arc<dyn GrokModelCatalogTransport>,
}

impl GrokModelCatalogClient {
    /// 注入一个严格的单次 GET transport
    #[must_use]
    pub fn new(transport: Arc<dyn GrokModelCatalogTransport>) -> Self {
        Self { transport }
    }

    /// 获取并验证一次完整快照
    ///
    /// # Errors
    ///
    /// transport、字节上限、wire、任一模型或 ETag 不合法时整轮失败
    pub async fn fetch(
        &self,
        session: &GrokModelCatalogSession,
    ) -> Result<GrokModelCatalogSnapshot, GrokModelCatalogError> {
        let request = GrokModelCatalogRequest::from_session(session)?;
        let response = self.transport.execute(request).await?;
        if session.api_base_url.is_some() {
            parse_api_key_model_catalog(response.body(), response.etag())
        } else {
            parse_grok_model_catalog(response.body(), response.etag())
        }
    }
}

impl fmt::Debug for GrokModelCatalogClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokModelCatalogClient")
            .field("transport", &"dyn GrokModelCatalogTransport")
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct GrokModelsWire {
    object: GrokModelsObject,
    data: Vec<GrokModelWire>,
}

#[derive(Debug, Deserialize)]
enum GrokModelsObject {
    #[serde(rename = "list")]
    List,
}

#[derive(Debug, Deserialize)]
struct GrokModelWire {
    id: Option<String>,
    model: String,
    name: Option<String>,
    description: Option<String>,
    context_window: Option<u64>,
    #[serde(default)]
    context_windows: Vec<NonZeroU64>,
    max_completion_tokens: Option<u64>,
    api_backend: Option<GrokCatalogApiBackend>,
    supported_in_api: Option<bool>,
    #[serde(default)]
    reasoning_efforts: Vec<GrokReasoningEffortOptionWire>,
    supports_backend_search: Option<bool>,
    stream_tool_calls: Option<bool>,
    hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GrokReasoningEffortOptionWire {
    value: GrokCatalogReasoningEffort,
    #[serde(default)]
    default: bool,
}

/// 解析唯一受支持的 Grok 官方完整快照
///
/// # Errors
///
/// 任一条目、重复 slug 或 ETag 不合法时整轮失败；上游新增的未知字段会忽略
pub fn parse_grok_model_catalog(
    body: &[u8],
    etag: Option<&str>,
) -> Result<GrokModelCatalogSnapshot, GrokModelCatalogError> {
    if body.len() > MAX_GROK_MODEL_CATALOG_BYTES {
        return Err(GrokModelCatalogError::ResponseTooLarge);
    }
    let wire: GrokModelsWire =
        serde_json::from_slice(body).map_err(|_| GrokModelCatalogError::InvalidWire)?;
    let GrokModelsWire {
        object: GrokModelsObject::List,
        data,
    } = wire;
    if data.is_empty() {
        return Err(GrokModelCatalogError::EmptySnapshot);
    }
    if data.len() > MAX_CATALOG_MODELS {
        return Err(GrokModelCatalogError::TooManyModels);
    }
    let etag = etag.map(validate_etag).transpose()?;

    let mut seen = BTreeSet::new();
    let mut models = Vec::with_capacity(data.len());
    for model in data {
        let model = normalize_model(model, valid_model_slug)?;
        if !seen.insert(model.request_model.as_str().to_owned()) {
            return Err(GrokModelCatalogError::DuplicateModelSlug);
        }
        models.push(model);
    }
    Ok(GrokModelCatalogSnapshot { models, etag })
}

fn parse_api_key_model_catalog(
    body: &[u8],
    etag: Option<&str>,
) -> Result<GrokModelCatalogSnapshot, GrokModelCatalogError> {
    #[derive(Deserialize)]
    struct Model {
        id: String,
        name: Option<String>,
        description: Option<String>,
        context_window: Option<u64>,
        max_completion_tokens: Option<u64>,
    }
    #[derive(Deserialize)]
    struct Catalog {
        data: Vec<Model>,
    }
    if body.len() > MAX_GROK_MODEL_CATALOG_BYTES {
        return Err(GrokModelCatalogError::ResponseTooLarge);
    }
    let catalog: Catalog =
        serde_json::from_slice(body).map_err(|_| GrokModelCatalogError::InvalidWire)?;
    if catalog.data.is_empty() {
        return Err(GrokModelCatalogError::EmptySnapshot);
    }
    if catalog.data.len() > MAX_CATALOG_MODELS {
        return Err(GrokModelCatalogError::TooManyModels);
    }
    let etag = etag.map(validate_etag).transpose()?;
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in catalog.data {
        if !seen.insert(model.id.clone()) {
            return Err(GrokModelCatalogError::DuplicateModelSlug);
        }
        models.push(normalize_model(
            GrokModelWire {
                id: Some(model.id.clone()),
                model: model.id,
                name: model.name,
                description: model.description,
                context_window: model.context_window,
                context_windows: Vec::new(),
                max_completion_tokens: model.max_completion_tokens,
                api_backend: Some(GrokCatalogApiBackend::Responses),
                supported_in_api: Some(true),
                reasoning_efforts: Vec::new(),
                supports_backend_search: None,
                stream_tool_calls: None,
                hidden: None,
            },
            valid_catalog_model_id,
        )?);
    }
    Ok(GrokModelCatalogSnapshot { models, etag })
}

fn normalize_model(
    wire: GrokModelWire,
    valid_model_id: fn(&str) -> bool,
) -> Result<GrokCatalogModel, GrokModelCatalogError> {
    let (context_window_tokens, max_context_window_tokens) = context_window_limits(&wire)?;
    let actual_model = wire.model;
    if !valid_model_id(&actual_model) {
        return Err(GrokModelCatalogError::InvalidModelSlug);
    }
    let request_model =
        UpstreamModelId::new(actual_model).map_err(|_| GrokModelCatalogError::InvalidModelSlug)?;

    if let Some(id) = wire.id.as_deref()
        && !valid_model_id(id)
    {
        return Err(GrokModelCatalogError::InvalidMetadata);
    }
    if let Some(name) = wire.name.as_deref() {
        validate_public_text(name, MAX_DISPLAY_NAME_BYTES, false)?;
    }
    if let Some(description) = wire.description.as_deref() {
        validate_public_text(description, MAX_DESCRIPTION_BYTES, true)?;
    }

    let max_output_tokens = optional_positive(wire.max_completion_tokens)?;
    let api_backend = wire
        .api_backend
        .filter(|backend| *backend != GrokCatalogApiBackend::Unknown);
    let responses_api = responses_evidence(wire.supported_in_api, api_backend);
    // 固定 CLI proxy 的对象菜单拥有档位与默认值，缺失声明时不替用户选择首项
    let mut default_reasoning_effort = None;
    let reasoning_efforts = wire
        .reasoning_efforts
        .into_iter()
        .filter_map(|option| {
            if option.value == GrokCatalogReasoningEffort::Unknown {
                return None;
            }
            if option.default && default_reasoning_effort.is_none() {
                default_reasoning_effort = Some(option.value);
            }
            Some(option.value)
        })
        .collect::<Vec<_>>();
    let reasoning_effort = if reasoning_efforts.is_empty() {
        GrokCatalogCapabilityEvidence::Unknown
    } else {
        GrokCatalogCapabilityEvidence::DeclaredNative
    };

    Ok(GrokCatalogModel {
        request_model,
        display_name: wire.name,
        capabilities: GrokCatalogCapabilities {
            responses_api,
            reasoning_effort,
            reasoning_efforts,
            default_reasoning_effort,
            backend_search: GrokCatalogCapabilityEvidence::from_wire(wire.supports_backend_search),
            streaming_tool_calls: GrokCatalogCapabilityEvidence::from_wire(wire.stream_tool_calls),
            api_backend,
        },
        limits: GrokCatalogLimits {
            context_window_tokens,
            max_context_window_tokens,
            max_output_tokens,
        },
        metadata: GrokCatalogMetadata {
            catalog_entry_id: wire.id,
            description: wire.description,
            hidden: wire.hidden,
        },
    })
}

fn context_window_limits(
    wire: &GrokModelWire,
) -> Result<(Option<NonZeroU64>, Option<NonZeroU64>), GrokModelCatalogError> {
    let default =
        optional_positive(wire.context_window)?.or_else(|| wire.context_windows.first().copied());
    let maximum = default
        .into_iter()
        .chain(wire.context_windows.iter().copied())
        .max();
    Ok((default, maximum))
}

fn responses_evidence(
    supported_in_api: Option<bool>,
    api_backend: Option<GrokCatalogApiBackend>,
) -> GrokCatalogCapabilityEvidence {
    match (supported_in_api, api_backend) {
        (Some(false), _)
        | (_, Some(GrokCatalogApiBackend::ChatCompletions | GrokCatalogApiBackend::Messages)) => {
            GrokCatalogCapabilityEvidence::DeclaredUnsupported
        }
        (None | Some(true), Some(GrokCatalogApiBackend::Responses)) => {
            GrokCatalogCapabilityEvidence::DeclaredNative
        }
        _ => GrokCatalogCapabilityEvidence::Unknown,
    }
}

fn optional_positive(value: Option<u64>) -> Result<Option<NonZeroU64>, GrokModelCatalogError> {
    value
        .map(|value| NonZeroU64::new(value).ok_or(GrokModelCatalogError::InvalidLimits))
        .transpose()
}

pub(crate) fn valid_catalog_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with("__")
        && value.bytes().all(|byte| byte.is_ascii_graphic())
        && UpstreamModelId::new(value).is_ok()
}

pub(crate) fn valid_model_slug(value: &str) -> bool {
    let mut bytes = value.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_alphanumeric())
        && value.len() <= 256
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !value.starts_with("__")
}

fn validate_public_text(
    value: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<(), GrokModelCatalogError> {
    if (!allow_empty && value.trim().is_empty())
        || value.len() > max_bytes
        || value.chars().any(char::is_control)
    {
        return Err(GrokModelCatalogError::InvalidMetadata);
    }
    Ok(())
}

pub(crate) fn validate_etag(value: &str) -> Result<String, GrokModelCatalogError> {
    let tag = value.strip_prefix("W/").unwrap_or(value);
    let bytes = tag.as_bytes();
    if value.len() > MAX_ETAG_BYTES
        || bytes.len() < 2
        || bytes.first() != Some(&b'"')
        || bytes.last() != Some(&b'"')
        || !bytes[1..bytes.len() - 1]
            .iter()
            .all(|byte| *byte == 0x21 || (0x23..=0x7e).contains(byte))
    {
        return Err(GrokModelCatalogError::InvalidEtag);
    }
    Ok(value.to_owned())
}

fn valid_secret_header(value: &SecretValue, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .expose()
            .bytes()
            .all(|byte| (0x20..=0x7e).contains(&byte))
}
