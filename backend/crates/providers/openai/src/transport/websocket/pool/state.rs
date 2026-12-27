//! WebSocket 连接池状态和值对象

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use futures::{StreamExt, stream::FuturesUnordered};
use sha2::{Digest, Sha256};
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::super::{
    diagnostics::CodexUpstreamDiagnostics, response_meta::CodexResponseMetadata,
};
use super::super::continuation::WebSocketContinuationState;
use super::super::pump::{PumpedWebSocket, WebSocketConnectionObservation};
use super::lease::WebSocketPoolConnectOutcome;

/// WebSocket 连接池 key
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodexWebSocketPoolKey {
    base_url: String,
    account_id: String,
    client_api_key_id: Option<String>,
    conversation_id: String,
    // 只区分本机物理连接，显式续接仍按逻辑身份和响应 ID 定位
    pub(super) http_lane: u8,
    connection_profile: String,
    response_exclusions: Vec<(&'static str, String)>,
    installation_id: Option<String>,
    routing_affinity_id: Option<Uuid>,
    fedramp_routing: bool,
    pub(in crate::transport::websocket) downstream_connection_id: String,
    egress_key: String,
    pub(super) proxy_capacity_key: String,
}

impl CodexWebSocketPoolKey {
    /// 构造连接池 key
    pub fn new(
        base_url: impl Into<String>,
        account_id: impl Into<String>,
        conversation_id: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            account_id: account_id.into(),
            client_api_key_id: None,
            conversation_id: conversation_id.into(),
            http_lane: 0,
            connection_profile: String::new(),
            response_exclusions: Vec::new(),
            installation_id: None,
            routing_affinity_id: None,
            fedramp_routing: false,
            downstream_connection_id: String::new(),
            egress_key: String::new(),
            proxy_capacity_key: String::new(),
        }
    }

    /// 安装身份参与逻辑连接归属，精确续写也不能跨安装身份复用旧握手
    pub(crate) fn with_installation_id(mut self, id: Option<&str>) -> Self {
        self.installation_id = id.map(str::to_owned);
        self
    }

    /// 区分实际 WebSocket opening 画像，防止复用旧 UA 或不同握手语义的连接
    pub(crate) fn with_connection_profile(mut self, connection_profile: impl Into<String>) -> Self {
        self.connection_profile = connection_profile.into();
        self
    }

    /// 上游只在握手时读取响应排除项，精确续接也必须匹配最终发出的头值
    pub(crate) fn with_response_exclusions(mut self, opening_headers: &[(String, String)]) -> Self {
        self.response_exclusions.clear();
        for header in ["x-codex-exclude", "x-codex-exclude-stream-fields"] {
            self.response_exclusions.extend(
                opening_headers
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case(header))
                    .map(|(_, value)| (header, value.clone())),
            );
        }
        self
    }

    /// 隔离同一逻辑会话中由不同下游 WebSocket 驱动的并发响应链
    pub(crate) fn with_downstream_connection_id(
        mut self,
        connection_id: impl Into<String>,
    ) -> Self {
        self.downstream_connection_id = connection_id.into();
        if !self.downstream_connection_id.is_empty() {
            self.http_lane = 0;
        }
        self
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account_id
    }

    pub(crate) fn with_routing_affinity(mut self, id: Option<Uuid>) -> Self {
        self.routing_affinity_id = id;
        self
    }

    /// 凭据声明的 FedRAMP 路由也是精确续接的边界，不能把旧响应交给另一条路由
    pub(crate) fn with_fedramp_routing(mut self, enabled: bool) -> Self {
        self.fedramp_routing = enabled;
        self
    }

    pub(crate) fn with_egress_key(mut self, key: &str) -> Self {
        self.egress_key = key.to_owned();
        self
    }

    pub(crate) fn with_outbound_proxy(
        mut self,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Self {
        self.proxy_capacity_key = super::proxy_capacity_key(proxy);
        self
    }

    pub(crate) fn conversation_id_hash(&self) -> String {
        short_sha256([self.conversation_id.as_str()])
    }

    pub(crate) fn stable_hash(&self) -> String {
        let routing_affinity = self
            .routing_affinity_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        let parts = [
            self.base_url.as_str(),
            self.account_id.as_str(),
            self.conversation_id.as_str(),
            self.connection_profile.as_str(),
            if self.fedramp_routing { "fedramp" } else { "" },
            self.installation_id.as_deref().unwrap_or_default(),
            self.downstream_connection_id.as_str(),
            self.egress_key.as_str(),
            routing_affinity.as_str(),
        ];
        short_sha256(
            parts.into_iter().chain(
                self.response_exclusions
                    .iter()
                    .flat_map(|(name, value)| [*name, value.as_str()]),
            ),
        )
    }

    pub(crate) fn with_client_api_key_id(mut self, id: Option<&str>) -> Self {
        self.client_api_key_id = id.map(str::to_owned);
        self
    }

    // 精确续接在本机和跨实例采用同一份逻辑连接边界，不含可由本轮接手的下游 ID
    // for_account 已在 egress_key 绑定 API Key 凭据版本或 OAuth 身份，Cookie 写回不改变后者
    fn logical_fields(&self) -> impl PartialEq + serde::Serialize + '_ {
        (
            &self.base_url,
            &self.account_id,
            &self.client_api_key_id,
            &self.installation_id,
            &self.conversation_id,
            &self.egress_key,
            self.routing_affinity_id.as_ref().map(Uuid::as_bytes),
            self.fedramp_routing,
            &self.response_exclusions,
        )
    }

    pub(in crate::transport::websocket) fn logical_digest(&self) -> Option<String> {
        self.client_api_key_id.as_ref()?;
        let bytes = serde_json::to_vec(&self.logical_fields()).ok()?;
        Some(hex::encode(Sha256::digest(bytes)))
    }

    pub(super) fn same_logical_connection(&self, other: &Self) -> bool {
        self.logical_fields() == other.logical_fields()
    }
}

const CONTINUATION_TOMBSTONE_TTL: Duration = Duration::from_mins(30);
const MAX_CONTINUATION_TOMBSTONES: usize = 4_096;

#[derive(Default)]
pub(super) struct WebSocketPoolState {
    pub(super) slots: HashMap<CodexWebSocketPoolKey, WebSocketPoolSlot>,
    pub(super) remote: HashMap<String, tokio_util::sync::CancellationToken>,
    pub(super) downstream_connections: HashMap<String, gateway_core::lifecycle::CancellationToken>,
    continuation_tombstones: VecDeque<WebSocketContinuationTombstone>,
    pub(super) shutting_down: bool,
}

struct WebSocketContinuationTombstone {
    key: CodexWebSocketPoolKey,
    response_id: String,
    observation: WebSocketConnectionObservation,
    expires_at: Instant,
}

impl WebSocketPoolState {
    pub(super) fn remember_continuation_loss(
        &mut self,
        key: &CodexWebSocketPoolKey,
        response_id: Option<&str>,
        observation: WebSocketConnectionObservation,
        now: Instant,
    ) {
        let Some(response_id) = response_id else {
            return;
        };
        self.prune_continuation_tombstones(now);
        self.continuation_tombstones.retain(|tombstone| {
            !(tombstone.key.same_logical_connection(key) && tombstone.response_id == response_id)
        });
        while self.continuation_tombstones.len() >= MAX_CONTINUATION_TOMBSTONES {
            self.continuation_tombstones.pop_front();
        }
        self.continuation_tombstones
            .push_back(WebSocketContinuationTombstone {
                key: key.clone(),
                response_id: response_id.to_owned(),
                observation,
                expires_at: now + CONTINUATION_TOMBSTONE_TTL,
            });
    }

    pub(super) fn continuation_loss(
        &mut self,
        key: &CodexWebSocketPoolKey,
        response_id: &str,
        now: Instant,
    ) -> Option<WebSocketConnectionObservation> {
        self.prune_continuation_tombstones(now);
        self.continuation_tombstones
            .iter()
            .rev()
            .find(|tombstone| {
                tombstone.key.same_logical_connection(key) && tombstone.response_id == response_id
            })
            .map(|tombstone| tombstone.observation.clone())
    }

    fn prune_continuation_tombstones(&mut self, now: Instant) {
        self.continuation_tombstones
            .retain(|tombstone| tombstone.expires_at > now);
    }
}

#[derive(Clone)]
pub(crate) struct CodexWebSocketConnectionMetadata {
    pub(crate) max_message_bytes: Option<usize>,
    pub(crate) routing_affinity: Option<crate::transport::routing_affinity::ChatGptRoutingAffinity>,
    pub(crate) turn_state: Option<String>,
    pub(crate) set_cookie_headers: Vec<String>,
    pub(crate) rate_limit_headers: Vec<(String, String)>,
    pub(crate) response_metadata: CodexResponseMetadata,
    pub(crate) diagnostics: CodexUpstreamDiagnostics,
}

#[derive(Clone, Copy)]
pub(crate) struct WebSocketConnectionLifetime {
    pub(crate) max_age: Duration,
    pub(crate) idle_timeout: Duration,
}

impl From<super::CodexWebSocketPoolConfig> for WebSocketConnectionLifetime {
    fn from(config: super::CodexWebSocketPoolConfig) -> Self {
        Self {
            max_age: config.max_age,
            idle_timeout: config.idle_timeout,
        }
    }
}

pub(crate) struct PooledWebSocketConnection {
    pub(crate) websocket: PumpedWebSocket,
    pub(crate) metadata: CodexWebSocketConnectionMetadata,
    pub(in crate::transport::websocket) continuation: WebSocketContinuationState,
    pub(crate) created_at: Instant,
    pub(crate) lifetime: WebSocketConnectionLifetime,
    // 首个已写入请求决定搜索能力，None 表示仅完成握手，后续工具变化不能覆盖此事实
    pub(crate) initial_search_declared: Option<bool>,
}

pub(super) enum WebSocketPoolSlot {
    Idle {
        connection: Box<PooledWebSocketConnection>,
        idle_since: Instant,
    },
    Busy(WebSocketPoolReservation),
    Connecting(WebSocketPoolConnecting),
}

impl WebSocketPoolSlot {
    pub(super) fn latest_response_id(&self) -> Option<&str> {
        match self {
            Self::Idle { connection, .. } => connection.continuation.latest_response_id(),
            Self::Busy(reservation) => reservation.latest_response_id.as_deref(),
            Self::Connecting(_) => None,
        }
    }
}

pub(super) struct WebSocketPoolConnecting {
    pub(super) id: Uuid,
    pub(super) progress: super::super::progress::OpeningProgress,
    pub(super) max_age: Duration,
    pub(super) outcome: watch::Sender<WebSocketPoolConnectOutcome>,
    pub(super) cancellation: CancellationToken,
}

#[derive(Clone)]
pub(super) struct WebSocketPoolReservation {
    pub(super) id: Uuid,
    pub(super) reserved_at: Instant,
    pub(super) max_age: Duration,
    pub(super) latest_response_id: Option<String>,
}

pub(super) async fn close_pooled_connection(connection: PooledWebSocketConnection) {
    connection.websocket.close_and_wait().await;
}

pub(super) async fn close_pooled_connections(connections: Vec<PooledWebSocketConnection>) {
    // 每条连接独立执行有界关闭，避免批量回收累计握手等待并拖延后续扫描
    let mut closing = connections
        .into_iter()
        .map(close_pooled_connection)
        .collect::<FuturesUnordered<_>>();
    while closing.next().await.is_some() {}
}

/// 取得连接和维护扫描共用的失效判断，保留原生续接丢失的具体原因
pub(super) fn idle_connection_loss(
    has_downstream_binding: bool,
    connection: &PooledWebSocketConnection,
    idle_since: Instant,
    now: Instant,
) -> Option<WebSocketConnectionObservation> {
    if connection.websocket.is_closed() {
        return Some(connection.websocket.observation());
    }
    let reason = if now.duration_since(connection.created_at) >= connection.lifetime.max_age {
        "max_age_expired"
    } else if !has_downstream_binding
        && now.duration_since(idle_since) >= connection.lifetime.idle_timeout
    {
        "idle_timeout_expired"
    } else {
        return None;
    };
    Some(connection.websocket.observation().with_exit_reason(reason))
}

fn short_sha256<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(hasher.finalize()).chars().take(12).collect()
}
