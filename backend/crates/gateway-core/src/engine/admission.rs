//! Client Key 准入、释放与进程启动恢复的中立契约

use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;

use crate::concurrency::{ConcurrencyWaitQueue, QueueClaim};
use crate::error::GatewayErrorKind;
use crate::lifecycle::{CancellationToken, Deadline, LeaseGuard};
use crate::policy::{ClientApiKeyId, RateLimits};

use super::{ExecutionStore, ModelRequestId};

impl crate::concurrency::WaitCancellation for CancellationToken {
    fn wait_cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.cancelled())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRequest {
    pub model_request_id: ModelRequestId,
    pub client_api_key_id: ClientApiKeyId,
    pub lease_ttl: Duration,
    /// 有等待者时只允许队首取得槽位，RPM 仍由原子准入检查
    pub allow_concurrency_acquire: bool,
    pub queue_claim: QueueClaim,
    pub limits: RateLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAdmissionRejection {
    RateLimited,
    ConcurrencyLimited,
}

/// 未取得 Key 租约的容量拒绝，账号排队沿用各自的执行错误分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLimit {
    Rate,
    Concurrency,
    QueueFull,
    QueueTimeout,
}

impl KeyLimit {
    pub const ERROR_KINDS: [&'static str; 4] = [
        Self::Rate.error_kind(),
        Self::Concurrency.error_kind(),
        Self::QueueFull.error_kind(),
        Self::QueueTimeout.error_kind(),
    ];
    pub const STATUS: http::StatusCode = http::StatusCode::TOO_MANY_REQUESTS;

    pub(super) const fn from_admission_error(kind: GatewayErrorKind) -> Option<Self> {
        match kind {
            GatewayErrorKind::KeyRateLimited => Some(Self::Rate),
            GatewayErrorKind::KeyConcurrencyLimited => Some(Self::Concurrency),
            GatewayErrorKind::ConcurrencyQueueFull => Some(Self::QueueFull),
            GatewayErrorKind::ConcurrencyQueueTimeout => Some(Self::QueueTimeout),
            _ => None,
        }
    }

    #[must_use]
    pub const fn error_kind(self) -> &'static str {
        match self {
            Self::Rate => GatewayErrorKind::KeyRateLimited.as_str(),
            Self::Concurrency => GatewayErrorKind::KeyConcurrencyLimited.as_str(),
            Self::QueueFull => "key_concurrency_queue_full",
            Self::QueueTimeout => "key_concurrency_queue_timeout",
        }
    }

    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Rate => "The API key's request rate limit was reached.",
            Self::Concurrency => "The API key's concurrency limit was reached.",
            Self::QueueFull => "The API key's concurrency queue is full.",
            Self::QueueTimeout => "Timed out waiting for available concurrency for this API key.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAdmissionDecision {
    Granted,
    Rejected(ClientAdmissionRejection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentAdmissionFact {
    pub model_request_id: ModelRequestId,
    pub started_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAdmissionFact {
    pub model_request_id: ModelRequestId,
    pub expires_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAdmissionRecovery {
    pub client_api_key_id: ClientApiKeyId,
    pub recent_requests: Vec<RecentAdmissionFact>,
    pub running_requests: Vec<RunningAdmissionFact>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientAdmissionRestoreResult {
    pub restored_recent_requests: u64,
    pub restored_running_requests: u64,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("client admission store is unavailable")]
pub struct ClientAdmissionError(#[source] pub Option<crate::error::ErrorSource>);

pub trait ClientAdmissionPort: Send + Sync {
    /// 执行服务在构造时取得等待队列。支持释放通知的实现共享同一队列，其他实现依赖定时重查
    fn admission_wait_queue(&self) -> ConcurrencyWaitQueue<ClientApiKeyId> {
        ConcurrencyWaitQueue::default()
    }

    /// 仅续期已经准入的并发槽位，不重复消费 RPM
    /// 刚准入时传入扣除本次申请耗时的剩余租期，接管未知租期的槽位时立即核验
    fn maintain(
        &self,
        _key: &ClientApiKeyId,
        _request: &ModelRequestId,
        _deadline: Deadline,
        _initial_ttl: Option<Duration>,
        _cancellation: CancellationToken,
    ) -> Box<dyn LeaseGuard> {
        Box::new(())
    }

    /// 请求 future 被取消时移交幂等释放，具体实现拥有异步清理执行器
    fn abandon(&self, client_api_key_id: &ClientApiKeyId, model_request_id: &ModelRequestId);

    fn admit(
        &self,
        request: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>>;

    fn release<'a>(
        &'a self,
        client_api_key_id: &'a ClientApiKeyId,
        model_request_id: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>>;

    fn restore(
        &self,
        recovery: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>>;
}

pub trait ClientAdmissionRecoveryPort: Send + Sync {
    fn load_recovery(
        &self,
        since: SystemTime,
    ) -> BoxFuture<'_, Result<Vec<ClientAdmissionRecovery>, ClientAdmissionError>>;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientAdmissionStartupRecoveryReport {
    pub expired_model_requests: u64,
    pub restored_clients: u64,
    pub restored_recent_requests: u64,
    pub restored_running_requests: u64,
}

/// 监听端口前完成 PostgreSQL 终态收敛与 Redis 热状态恢复
pub async fn restore_client_admission_startup(
    execution: &dyn ExecutionStore,
    recovery: &dyn ClientAdmissionRecoveryPort,
    admissions: &dyn ClientAdmissionPort,
    now: SystemTime,
) -> Result<ClientAdmissionStartupRecoveryReport, ClientAdmissionError> {
    // 集群加入只验证已建立的协调状态，不能靠请求观测重放其他实例正在收尾的占位
    if admissions.admission_wait_queue().is_shared() {
        return Ok(ClientAdmissionStartupRecoveryReport::default());
    }
    let expired = execution
        .recover_expired(now)
        .await
        .map_err(|source| ClientAdmissionError(Some(source.into())))?;
    let since = now
        .checked_sub(Duration::from_secs(61))
        .ok_or(ClientAdmissionError(None))?;
    let recoveries = recovery.load_recovery(since).await?;
    let restored_clients = u64::try_from(recoveries.len()).unwrap_or(u64::MAX);
    let mut restored_recent_requests = 0_u64;
    let mut restored_running_requests = 0_u64;
    for recovery in recoveries {
        let restored = admissions.restore(recovery).await?;
        restored_recent_requests =
            restored_recent_requests.saturating_add(restored.restored_recent_requests);
        restored_running_requests =
            restored_running_requests.saturating_add(restored.restored_running_requests);
    }
    Ok(ClientAdmissionStartupRecoveryReport {
        expired_model_requests: expired.requests,
        restored_clients,
        restored_recent_requests,
        restored_running_requests,
    })
}
