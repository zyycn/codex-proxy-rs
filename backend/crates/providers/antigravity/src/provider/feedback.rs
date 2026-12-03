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
        if error.send_state() != UpstreamSendState::Sent
            || !matches!(
                error.kind(),
                Kind::Unauthorized | Kind::RateLimited | Kind::PermissionDenied
            )
        {
            return error;
        }
        // 明确拒绝没有生成结果；换号仍受 Core 的交付屏障、范围与预算约束
        let error = error.with_replay_safe().with_pre_delivery_retry();
        if !records_account_feedback {
            return error;
        }
        let feedback = async {
            match error.kind() {
                Kind::PermissionDenied => {
                    // 只有 Google 明确要求账号级人工验证才改账号状态；
                    // 其他 PermissionDenied 可能只是模型或项目级限制
                    if !crate::transport::is_validation_required(&error) {
                        return Ok(());
                    }
                    self.accounts
                        .apply_state_change(gateway_core::account::AccountStateChange {
                            account_id: account.id().clone(),
                            expected_revision: account.revision(),
                            credential_state: gateway_core::account::CredentialState::Invalid,
                            observed_at: SystemTime::now(),
                            error_reason: Some(
                                gateway_core::account::AccountErrorReason::AccountUnverified,
                            ),
                            message: Some("上游要求完成账号验证（VALIDATION_REQUIRED）".into()),
                        })
                        .await
                        .map_err(|_| ())?;
                }
                Kind::Unauthorized => {
                    if account.authentication_kind() == crate::credential::api_key::API_KEY {
                        self.accounts
                            .apply_state_change(gateway_core::account::AccountStateChange {
                                account_id: account.id().clone(),
                                expected_revision: account.revision(),
                                credential_state: gateway_core::account::CredentialState::Invalid,
                                observed_at: SystemTime::now(),
                                error_reason: Some(
                                    gateway_core::account::AccountErrorReason::CredentialInvalid,
                                ),
                                message: Some("上游拒绝 API Key".into()),
                            })
                            .await
                            .map_err(|_| ())?;
                        return Ok(());
                    }
                    // 资源服务拒绝 AT 不能证明 RT 失效，续期仍由已有 OAuth worker 负责
                    self.accounts
                        .expire_access_token(account, SystemTime::now())
                        .await
                        .map_err(|_| ())?;
                }
                Kind::RateLimited => {
                    if let Some(until) = error
                        .retry_after()
                        .and_then(|delay| SystemTime::now().checked_add(delay))
                    {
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
