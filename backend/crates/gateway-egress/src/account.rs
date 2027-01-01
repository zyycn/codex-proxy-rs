//! 将账号出站权限绑定到请求，保留各传输的客户端、连接池和错误类型

use gateway_core::{
    account::{AccountOutboundPolicy, ProviderAccountId, ProviderAccountStore},
    error::{ProviderError, ProviderErrorKind},
    upstream::UpstreamSendState,
};

#[derive(Clone)]
pub struct AccountEgress {
    id: ProviderAccountId,
    policy: AccountOutboundPolicy,
}

impl std::fmt::Debug for AccountEgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountEgress").finish_non_exhaustive()
    }
}

impl AccountEgress {
    #[must_use]
    pub fn new(store: &dyn ProviderAccountStore, id: &ProviderAccountId) -> Self {
        Self::bind(store.outbound_policy(), id)
    }

    #[must_use]
    pub fn bind(policy: AccountOutboundPolicy, id: &ProviderAccountId) -> Self {
        Self {
            id: id.clone(),
            policy,
        }
    }

    #[must_use]
    pub const fn account_id(&self) -> &ProviderAccountId {
        &self.id
    }

    /// 独立握手或同步入队也必须经过同一权限入口
    pub fn ensure_allowed(&self) -> Result<(), ProviderError> {
        if self.policy.allows(&self.id) {
            return Ok(());
        }
        Err(ProviderError::new(
            ProviderErrorKind::NoEligibleAccount,
            UpstreamSendState::NotSent,
        ))
    }

    /// 在首次轮询发送任务前检查，拒绝时不驱动传输，也不触发网络错误恢复
    pub async fn execute<F: Future>(&self, send: F) -> Result<F::Output, ProviderError> {
        self.ensure_allowed()?;
        Ok(send.await)
    }
}
