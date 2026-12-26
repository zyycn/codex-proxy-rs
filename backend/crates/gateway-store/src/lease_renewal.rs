//! 请求资源的续期任务随 guard 回收；失败不能让仍在执行的请求失去并发约束

use std::time::Duration;

use futures::future::BoxFuture;
use gateway_core::lifecycle::{
    CancellationReason, CancellationToken, Deadline, LeaseFailure, REQUEST_LEASE_TTL,
    RequestLeaseKind,
};

use crate::StoreResult;

pub(crate) struct LeaseRenewal(tokio::task::JoinHandle<()>);

impl LeaseRenewal {
    pub(crate) fn spawn(
        deadline: Deadline,
        initial_ttl: Option<Duration>,
        cancellation: Option<(CancellationToken, RequestLeaseKind)>,
        mut renew: impl FnMut(Duration) -> BoxFuture<'static, StoreResult<bool>> + Send + 'static,
    ) -> Option<Self> {
        let renew_interval = REQUEST_LEASE_TTL / 3;
        let mut ttl = initial_ttl
            .unwrap_or(REQUEST_LEASE_TTL)
            .min(REQUEST_LEASE_TTL);
        if let Some(remaining) = deadline.remaining() {
            // 首租能覆盖显式截止且请求会在正常复核周期内结束，无需启动续期任务
            if initial_ttl.is_some() && remaining <= ttl.min(renew_interval) {
                return None;
            }
            ttl = ttl.min(remaining);
        }
        let started = tokio::time::Instant::now();
        let mut expires = started + ttl;
        // 刚取得的租约以剩余租期为准，接管未知租龄的租约时立即核验
        let mut next = initial_ttl.map(|_| started + ttl / 3);
        let task = tokio::spawn(async move {
            let cancelled = async {
                match &cancellation {
                    Some((cancellation, _)) => cancellation.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(cancelled);
            let failure = loop {
                if let Some(at) = next {
                    tokio::select! {
                        biased;
                        () = &mut cancelled => return,
                        () = tokio::time::sleep_until(at.min(expires)) => {}
                    }
                    // 唤醒时可能已经错过续期窗口，到期优先于发起下一次续期
                    if tokio::time::Instant::now() >= expires {
                        break LeaseFailure::Expired;
                    }
                }
                let ttl = deadline.bounded(REQUEST_LEASE_TTL);
                if ttl.is_zero() {
                    break LeaseFailure::Expired;
                }
                let renewed_until = tokio::time::Instant::now() + ttl;
                let result = tokio::select! {
                    biased;
                    () = &mut cancelled => return,
                    result = tokio::time::timeout_at(expires, renew(ttl)) => result,
                };
                let delay = match result {
                    Ok(Ok(true)) => {
                        expires = renewed_until;
                        renew_interval
                    }
                    Ok(Ok(false)) => break LeaseFailure::Lost,
                    Err(_) => break LeaseFailure::RenewalTimedOut,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "请求租约续期失败，将在租约有效期内重试");
                        Duration::from_secs(1)
                    }
                };
                next = Some(tokio::time::Instant::now() + delay);
            };
            // 显式执行截止由 Core 归类为 timeout，租约不把它抢先改成 cancelled
            if !deadline.is_elapsed()
                && let Some((cancellation, kind)) = &cancellation
            {
                cancellation.cancel_with_reason(CancellationReason::Lease {
                    kind: *kind,
                    failure,
                });
            }
        });
        Some(Self(task))
    }
}

impl Drop for LeaseRenewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}
