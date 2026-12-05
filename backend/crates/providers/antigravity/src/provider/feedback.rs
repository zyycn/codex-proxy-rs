//! 按实际发送状态记录账号失败和模型冷却

use super::AntigravityProvider;
use gateway_core::{
    account::ProviderAccount,
    error::{ProviderError, ProviderErrorKind as Kind},
    provider_ports::{ProviderCooldownScope, ProviderScopedCooldown},
    routing::UpstreamModelId,
    upstream::UpstreamSendState,
};
use std::time::{Duration, SystemTime};

impl AntigravityProvider {
    pub(super) async fn record_failure(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
        records_account_feedback: bool,
        error: ProviderError,
    ) -> ProviderError {
        if error.send_state() != UpstreamSendState::Sent {
            return error;
        }
        // 明确拒绝没有生成结果；换号仍受 Core 的交付屏障、范围与预算约束
        let error = if !error.retry_is_prohibited()
            && matches!(
                error.kind(),
                Kind::Unauthorized
                    | Kind::RateLimited
                    | Kind::QuotaExhausted
                    | Kind::UpstreamCapacityUnavailable
            ) {
            error.with_replay_safe().with_pre_delivery_retry()
        } else {
            error
        };
        if !records_account_feedback {
            return error;
        }
        crate::credential::record_account_failure(self.accounts.as_ref(), account, &error).await;
        let feedback = async {
            match error.kind() {
                Kind::RateLimited | Kind::QuotaExhausted | Kind::UpstreamCapacityUnavailable => {
                    let now = SystemTime::now();
                    let until = error
                        .retry_after()
                        .and_then(|delay| now.checked_add(delay))
                        .or_else(|| {
                            if error.kind() == Kind::QuotaExhausted
                                && account.authentication_kind() == "oauth"
                            {
                                now.checked_add(crate::credential::quota::QUOTA_RETRY_FALLBACK)
                            } else {
                                None
                            }
                        });
                    if let Some(until) = until {
                        self.cooldowns
                            .put_scoped_if_later(ProviderScopedCooldown::new(
                                account.id().clone(),
                                account.revision(),
                                ProviderCooldownScope::upstream_model(model.clone()),
                                until,
                            ))
                            .await
                            .map_err(|_| ())?;
                    }
                }
                _ => {}
            }
            Ok::<(), ()>(())
        };
        if !matches!(
            tokio::time::timeout(Duration::from_millis(100), feedback).await,
            Ok(Ok(()))
        ) {
            tracing::warn!("Antigravity 失败反馈未能写入共享状态");
        }
        error
    }
}
