//! Responses WebSocket 请求与续接模型

use std::fmt;

use tungstenite::Utf8Bytes;

use crate::transport::protocol::responses::{
    CodexResponsesRequest, TransportRequirement, transport_requirement,
};

/// WebSocket opening 描述
#[derive(Clone)]
pub struct CodexWebSocketConnection {
    pub(in crate::transport) egress: Option<gateway_egress::AccountEgress>,
    pub(crate) connection_budget: Option<gateway_core::engine::connection::ConnectionBudget>,
    pub(crate) outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    pub(super) endpoint: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) permessage_deflate: bool,
}

impl fmt::Debug for CodexWebSocketConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexWebSocketConnection")
            .field("endpoint", &"<redacted>")
            .field("header_count", &self.headers.len())
            .field("permessage_deflate", &self.permessage_deflate)
            .finish_non_exhaustive()
    }
}

// 请求预算和代理额度不是连接身份，额度调整不能改变已有连接的复用合同
impl PartialEq for CodexWebSocketConnection {
    fn eq(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.headers == other.headers
            && self.permessage_deflate == other.permessage_deflate
            && self
                .outbound_proxy
                .as_ref()
                .map(gateway_core::account::OutboundProxy::expose_url)
                == other
                    .outbound_proxy
                    .as_ref()
                    .map(gateway_core::account::OutboundProxy::expose_url)
    }
}
impl Eq for CodexWebSocketConnection {}

/// 已构造完成的 Responses WebSocket 请求描述
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexWebSocketRequest {
    pub(crate) opening: ResponseCreateOpening,
    pub(super) payload_text: Utf8Bytes,
}

/// 建连与选择连接只读取路由和续接要求，原生推理帧在连接就绪后编码
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResponseCreateOpening {
    pub(crate) connection: CodexWebSocketConnection,
    pub(super) continuation: WebSocketContinuationRequirement,
    pub(super) socket_attempt: Option<Box<crate::transport::protocol::responses::SocketAttempt>>,
    // 仅 Codex backend 约束首包搜索初始化，API Key 的 Responses API 不采用此规则
    pub(super) codex_search_declared: Option<bool>,
}

/// 当前 WebSocket 请求对 previous response 状态的要求
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketContinuationRequirement {
    /// 不依赖任何已有响应状态
    NewChain,
    /// 上游已持久化 response，可在新连接 hydration
    Persisted { response_id: String },
    /// Provider 没有跨目标路由所有权，只允许 Engine 选定的单个凭据原样尝试
    ExternalUnknown { response_id: String },
    /// `store=false` response，只能在拥有该 ID 的原连接续接
    ConnectionLocal { response_id: String },
}

impl WebSocketContinuationRequirement {
    pub(super) fn from_request(request: &CodexResponsesRequest) -> Self {
        let response_id = request.previous_response_id().map(ToString::to_string);
        match (transport_requirement(request), response_id) {
            (TransportRequirement::ExactWebSocketContinuation, Some(response_id)) => {
                Self::ConnectionLocal { response_id }
            }
            (TransportRequirement::PersistedContinuation, Some(response_id)) => {
                Self::Persisted { response_id }
            }
            (TransportRequirement::ExternalUnknown, Some(response_id)) => {
                Self::ExternalUnknown { response_id }
            }
            _ => Self::NewChain,
        }
    }

    pub(super) fn permits_fresh_connection(&self) -> bool {
        matches!(
            self,
            Self::NewChain | Self::Persisted { .. } | Self::ExternalUnknown { .. }
        )
    }
}

/// 连接本地 previous response 无法满足的原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousResponseUnavailableReason {
    PoolUnavailable,
    FreshConnectionRequired,
    ConnectionBusy,
    LatestResponseMismatch,
    ReusedConnectionLost,
    UpstreamRejected,
    PayloadTooLarge,
}

impl PreviousResponseUnavailableReason {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::PoolUnavailable => "pool_unavailable",
            Self::FreshConnectionRequired => "fresh_connection_required",
            Self::ConnectionBusy => "connection_busy",
            Self::LatestResponseMismatch => "latest_response_mismatch",
            Self::ReusedConnectionLost => "reused_connection_lost",
            Self::PayloadTooLarge => "transport_payload_too_large",
            Self::UpstreamRejected => "upstream_rejected",
        }
    }
}

impl fmt::Display for PreviousResponseUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl CodexWebSocketRequest {
    /// 返回连接描述
    pub fn connection(&self) -> &CodexWebSocketConnection {
        &self.opening.connection
    }

    /// 返回将要发送的完整 `response.create` 文本
    pub fn payload_text(&self) -> &str {
        &self.payload_text
    }

    /// 返回连接续接要求
    pub fn continuation(&self) -> &WebSocketContinuationRequirement {
        &self.opening.continuation
    }
}

impl ResponseCreateOpening {
    pub(crate) fn with_payload(self, payload_text: Utf8Bytes) -> CodexWebSocketRequest {
        CodexWebSocketRequest {
            opening: self,
            payload_text,
        }
    }
}

impl CodexWebSocketConnection {
    pub(super) fn ensure_outbound(&self) -> Result<(), super::CodexWebSocketExchangeError> {
        if let Some(egress) = &self.egress {
            egress
                .ensure_allowed()
                .map_err(|error| super::CodexWebSocketExchangeError::Outbound(Box::new(error)))?;
        }
        Ok(())
    }

    pub(crate) fn replace_outbound(&mut self, endpoint: String, headers: Vec<(String, String)>) {
        self.endpoint = endpoint;
        self.headers = headers;
    }

    pub(crate) fn set_peer_route(&mut self, path: Option<&str>) {
        self.headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case(gateway_protocol::peer::ROUTE_HEADER));
        if let Some(path) = path {
            self.headers.push((
                gateway_protocol::peer::ROUTE_HEADER.to_owned(),
                path.to_owned(),
            ));
        }
    }

    /// 构造待打开的 WebSocket 连接描述
    pub fn new(endpoint: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self {
            endpoint: endpoint.into(),
            headers,
            permessage_deflate: true,
            egress: None,
            outbound_proxy: None,
            connection_budget: None,
        }
    }

    /// 返回 WebSocket endpoint
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// 返回按发送顺序保存的请求头
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }
}
