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
        recovery_token: Option<&str>,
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
        if error.kind() == Kind::Unauthorized
            && error.upstream_status() == Some(401)
            && !error.retry_is_prohibited()
            && !error.same_account_retry_blocked()
            && let Some(token) = recovery_token
            && self.credentials.recover_unauthorized(account, token).await
        {
            return error.with_credential_recovery().with_same_account_retry();
        }
        if !matches!(
            error.kind(),
            Kind::RateLimited | Kind::QuotaExhausted | Kind::UpstreamCapacityUnavailable
        ) {
            return error;
        }
        let grouped =
            error.kind() == Kind::QuotaExhausted && account.authentication_kind() == "oauth";
        let now = SystemTime::now();
        let Some(until) = error
            .retry_after()
            .or_else(|| grouped.then_some(crate::credential::quota::QUOTA_RETRY_FALLBACK))
            .and_then(|delay| now.checked_add(delay))
        else {
            return error;
        };
        if grouped {
            match tokio::time::timeout(
                Duration::from_secs(1),
                self.quota
                    .record_group_rejection(account, model.as_str(), now, until),
            )
            .await
            {
                Ok(Ok(true)) => return error,
                Ok(Ok(false)) => {}
                _ => tracing::warn!("Antigravity 额度组反馈未能保存，按目标模型冷却"),
            }
        }
        let write = self
            .cooldowns
            .put_scoped_if_later(ProviderScopedCooldown::new(
                account.id().clone(),
                account.revision(),
                ProviderCooldownScope::upstream_model(model.clone()),
                until,
            ));
        if !matches!(
            tokio::time::timeout(Duration::from_millis(100), write).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("Antigravity 模型冷却未能写入共享状态");
        }
        error
    }
}
