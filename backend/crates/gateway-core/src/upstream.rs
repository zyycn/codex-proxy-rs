//! 上游调用跨 Engine、Event、Error 与 Provider 共享的中立边界事实

use std::{fmt, num::NonZeroU32};

use crate::validation::{IdentifierError, validate_text};

/// 拨号目标只按主机与端口识别；认证、协议与连接上限不改变 TCP 入口
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyEndpoint {
    host: String,
    port: u16,
}

impl ProxyEndpoint {
    pub(crate) fn new(host: &str, port: u16) -> Self {
        Self {
            host: host.to_ascii_lowercase(),
            port,
        }
    }

    pub(crate) fn matches(&self, host: &str, port: u16) -> bool {
        self.port == port && host.eq_ignore_ascii_case(&self.host)
    }
}

impl fmt::Debug for ProxyEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProxyEndpoint(<redacted>)")
    }
}

/// 上游是否可能已经收到业务 payload
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamSendState {
    NotSent,
    Sent,
    Ambiguous,
}

impl UpstreamSendState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSent => "not_sent",
            Self::Sent => "sent",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// 上游 transport 注册名称
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UpstreamTransport(String);

impl UpstreamTransport {
    /// 校验 transport 名称
    ///
    /// # Errors
    ///
    /// 名称无效时返回错误
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 64, true, None)?;
        Ok(Self(value))
    }

    /// 返回 transport 名称
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Adapter 已明确分类为非 bearer 的不透明上游值
///
/// Core 不解释或校验内容，只通过自定义 [`Debug`] 避免它意外进入日志
/// 协议 adapter
/// 可在原客户端响应中读取原值
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct OpaqueUpstreamValue(String);

impl OpaqueUpstreamValue {
    /// 原样保存上游值
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 返回已经由 adapter 安全分类的原值
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for OpaqueUpstreamValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OpaqueUpstreamValue(<redacted-from-Debug>)")
    }
}

/// Provider 可为当前 attempt 选择的请求局部传输档位
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AttemptTransport {
    /// 使用 Provider 的默认传输策略
    #[default]
    Default,
    /// 固定账号重试 Provider 的首选传输；序号由 Provider 的独立预算驱动
    Retry(NonZeroU32),
    /// 使用 Provider 定义的备用传输
    Fallback,
}

/// Provider 从实际失败响应或错误事件提取的原始结构化字段
/// 不承载本地错误、状态推导、客户端文案改写或非结构化正文
#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamFailureFields {
    pub status: Option<u16>,
    pub code: Option<String>,
    pub error_type: Option<String>,
    pub message: Option<String>,
}

impl fmt::Debug for UpstreamFailureFields {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpstreamFailureFields")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// 集群物理连接占用到 socket 析构，续期失败时必须停止使用
#[async_trait::async_trait]
pub trait ProxySocketLease: Send + Sync {
    async fn lost(&self);
}

/// 物理连接持有者的共享登记，失效时只撤销自己的代次
pub trait SocketRegistration: Send + Sync {
    /// 仅当同一实例已为同一连接成功发布不同代次时，释放旧句柄并跳过撤销
    fn superseded(self: Box<Self>);
}

/// 部署内的连接目录，仅登记实例直连地址、请求摘要和不透明代次
#[async_trait::async_trait]
pub trait SocketDirectory: ProxySocketBudget {
    /// 仅就绪的 Gateway 续期，停止接收委托时撤销本次启动的地址
    async fn set_gateway_address(
        &self,
        instance: &str,
        address: Option<std::net::SocketAddr>,
    ) -> std::io::Result<()>;
    async fn gateway_address(&self, instance: &str) -> Option<std::net::SocketAddr>;
    async fn publish(
        &self,
        socket: &str,
        generation: &str,
    ) -> std::io::Result<Box<dyn SocketRegistration>>;
    async fn authorize(&self, attempt: &str, scope: &str) -> std::io::Result<()>;
    async fn redeem(
        &self,
        attempt: &str,
        scope: &str,
        socket: &str,
        generation: &str,
    ) -> std::io::Result<()>;
}

/// 代理物理连接容量也适用于没有跨节点接收入口的内部调用方
#[async_trait::async_trait]
pub trait ProxySocketBudget: Send + Sync {
    async fn acquire_proxy(
        &self,
        proxy: &str,
        limit: usize,
    ) -> std::io::Result<Option<Box<dyn ProxySocketLease>>>;
}

/// 已经双向认证和核销委托的单次全双工通道，帧由 Provider 解释
pub struct SocketLink {
    pub send: std::pin::Pin<Box<dyn futures::Sink<bytes::Bytes, Error = std::io::Error> + Send>>,
    pub receive: futures::stream::BoxStream<'static, std::io::Result<bytes::Bytes>>,
}

/// 仅由持有本地连接的 Provider 实现，入口不可转交第二次
#[async_trait::async_trait]
pub trait SocketOwner: Send + Sync {
    async fn execute(
        &self,
        socket: String,
        generation: String,
        scope: bytes::Bytes,
        link: SocketLink,
    );
}

/// Host 负责登记地址解析、内部信任和一次性授权，协议字段不进入 Core
#[async_trait::async_trait]
pub trait SocketRelayPort: Send + Sync {
    fn instance_id(&self) -> &str;
    fn directory(&self) -> &dyn SocketDirectory;
    async fn open(
        &self,
        target: &str,
        attempt: &str,
        socket: &str,
        generation: &str,
        scope: bytes::Bytes,
    ) -> std::io::Result<SocketLink>;
}
