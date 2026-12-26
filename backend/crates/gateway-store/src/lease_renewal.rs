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
    ) -> Self {
        // 已有明确的初始租期时按正常节奏续期，未知时先确认租约仍存在
        let ttl = deadline.bounded(initial_ttl.unwrap_or(REQUEST_LEASE_TTL));
        let started = tokio::time::Instant::now();
        let mut expires = started + ttl;
        let mut next = initial_ttl.map(|_| started + ttl / 3);
        Self(tokio::spawn(async move {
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
                        () = tokio::time::sleep_until(expires) => break LeaseFailure::Expired,
                        () = tokio::time::sleep_until(at) => {}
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
                        REQUEST_LEASE_TTL / 3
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
        }))
    }
}

impl Drop for LeaseRenewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}
