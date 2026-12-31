//! 平台插件自行构造鉴权，宿主只管理租约、代理、计费与失败反馈

use std::{sync::Arc, time::SystemTime};

use futures::future::BoxFuture;
use gateway_core::{
    account::{CredentialRevision, OutboundProxy, ProviderAccount, ProviderAccountId},
    engine::{middleware::MiddlewareHeader, upstream_adapter::UpstreamAccountConnection},
    error::ProviderError,
    metering::{CalculatedCost, Usage},
    provider_ports::{ProviderCooldown, ProviderCooldownPort, ProviderLeaseGuard},
};

use super::pricing::TokenPricing;

pub(super) struct Connection {
    pub(super) account: ProviderAccount,
    pub(super) pricing: Option<TokenPricing>,
    pub(super) cooldowns: Arc<dyn ProviderCooldownPort>,
    pub(super) _lease: Box<dyn ProviderLeaseGuard>,
}

impl UpstreamAccountConnection for Connection {
    fn account_id(&self) -> &ProviderAccountId {
        self.account.id()
    }

    fn credential_revision(&self) -> CredentialRevision {
        self.account.revision()
    }

    fn authentication_kind(&self) -> &str {
        self.account.authentication_kind()
    }

    fn outbound_proxy(&self) -> Option<&OutboundProxy> {
        self.account.outbound_proxy()
    }

    fn authorization(&self) -> Result<Vec<MiddlewareHeader>, ProviderError> {
        Ok(Vec::new())
    }

    fn calculate_cost(&self, _: Option<&str>, usage: &Usage) -> Option<CalculatedCost> {
        self.pricing.as_ref()?.calculate(usage)
    }

    fn record_failure(&self, error: ProviderError) -> BoxFuture<'_, ProviderError> {
        Box::pin(async move {
            // 只有本次受管连接证实的上游拒绝可以触发重放，插件故障不能触发改道
            if !error.replay_is_safe() {
                return error.with_retry_prohibited();
            }
            if let Some(until) = error
                .retry_after()
                .and_then(|delay| SystemTime::now().checked_add(delay))
            {
                let cooldown = ProviderCooldown::new(
                    self.account_id().clone(),
                    self.credential_revision(),
                    until,
                );
                if self.cooldowns.put_if_later(cooldown).await.is_err() {
                    tracing::warn!("无法记录插件平台的账号限流");
                }
            }
            error
        })
    }
}
