//! 资源服务的明确拒绝更新账号访问状态，普通授权失败只触发 AT 续期

use crate::transport::{AccountRejection, account_rejection};
use gateway_core::{
    account::{
        AccountErrorReason, AccountStateChange, CredentialState, ProviderAccount,
        ProviderAccountStore,
    },
    error::{ProviderError, ProviderErrorKind, StoreError},
    upstream::UpstreamSendState,
};
use std::time::{Duration, SystemTime};

pub(crate) async fn record_account_failure(
    accounts: &dyn ProviderAccountStore,
    account: &ProviderAccount,
    error: &ProviderError,
) {
    if error.send_state() != UpstreamSendState::Sent {
        return;
    }
    let state = match account_rejection(error) {
        Some(AccountRejection::VerificationRequired) => Some((
            CredentialState::Invalid,
            AccountErrorReason::AccountUnverified,
            "Google 要求验证账号，完成验证后恢复账号状态",
        )),
        Some(AccountRejection::Banned) => Some((
            CredentialState::Banned,
            AccountErrorReason::AccountBanned,
            "Google 已停用账号",
        )),
        None if error.kind() == ProviderErrorKind::Unauthorized
            && account.authentication_kind() == super::api_key::API_KEY =>
        {
            Some((
                CredentialState::Invalid,
                AccountErrorReason::CredentialInvalid,
                "上游拒绝 API Key",
            ))
        }
        None => None,
    };
    let feedback = async {
        if let Some((credential_state, error_reason, message)) = state {
            accounts
                .apply_state_change(AccountStateChange {
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    credential_state,
                    observed_at: SystemTime::now(),
                    error_reason: Some(error_reason),
                    message: Some(message.into()),
                })
                .await?;
        } else if error.kind() == ProviderErrorKind::Unauthorized {
            // 拒绝 AT 不能证明 RT 失效；请求内未能恢复时仍由 OAuth worker 续期
            accounts
                .expire_access_token(account, SystemTime::now())
                .await?;
        }
        Ok::<_, StoreError>(())
    };
    if !matches!(
        tokio::time::timeout(Duration::from_millis(100), feedback).await,
        Ok(Ok(()))
    ) {
        tracing::warn!("Antigravity 账号失败反馈未能写入共享状态");
    }
}
