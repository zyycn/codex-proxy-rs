//! 平台插件自行构造鉴权，宿主只管理租约、代理、计费与失败反馈

use std::{
    sync::Arc,
    time::{Instant, SystemTime},
};

use futures::future::BoxFuture;
use gateway_admin::model::plugin_provider::ProviderExecutionCheck;
use gateway_core::{
    account::{
        AccountHistorySnapshot, AccountRelation, CredentialRevision, OutboundProxy,
        ProviderAccount, ProviderAccountId,
    },
    engine::{
        AttemptContext,
        middleware::MiddlewareHeader,
        provider::{ProviderCallMetadata, ProviderSelectionObservation},
        upstream_adapter::UpstreamAccountConnection,
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    metering::{CalculatedCost, Usage},
    provider_ports::{ProviderCooldown, ProviderCooldownPort, ProviderLeaseGuard},
    routing::{ContributedModel, FrozenAccountScope, UpstreamModelId},
    upstream::UpstreamTransport,
};
use secrecy::SecretString;

use super::{PluginProvider, pricing::TokenPricing, reject};

pub(super) struct Account {
    pub(super) metadata: ProviderCallMetadata,
    pub(super) connection: Arc<Connection>,
    pub(super) check: ProviderExecutionCheck,
    pub(super) credential: SecretString,
    pub(super) relation: AccountRelation,
}

impl PluginProvider {
    pub(super) fn transport(&self) -> Result<UpstreamTransport, ProviderError> {
        UpstreamTransport::new(
            self.registration
                .upstream
                .as_ref()
                .map_or("plugin", |upstream| upstream.transport.as_str()),
        )
        .map_err(|_| reject(Kind::Protocol))
    }

    pub(super) async fn admit_account(
        &self,
        context: &AttemptContext,
        scope: &Arc<FrozenAccountScope>,
        model: Option<(&UpstreamModelId, &ContributedModel)>,
        session: Option<&str>,
        bound: Option<&ProviderAccountId>,
        pricing: Option<TokenPricing>,
    ) -> Result<Account, ProviderError> {
        let start = Instant::now();
        let admitted = self
            .select_account(context, scope, model, session, bound)
            .await?;
        let selected = admitted.value;
        let account_id = selected.account.id().clone();
        let metadata = match model {
            Some((id, _)) => ProviderCallMetadata::new(
                self.provider.clone(),
                id.clone(),
                account_id,
                self.transport()?,
            ),
            None => ProviderCallMetadata::for_provider_endpoint(
                self.provider.clone(),
                account_id,
                self.transport()?,
            ),
        }
        .with_credential_revision(selected.account.revision())
        .with_account_snapshot(Some(AccountHistorySnapshot::from_account(
            &selected.account,
        )))
        .with_selection_observation(ProviderSelectionObservation::new(
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            selected.capacity,
        ));
        let connection = Arc::new(Connection {
            outbound: self.outbound.clone(),
            account: selected.account,
            pricing,
            cooldowns: Arc::clone(&self.cooldowns),
            _lease: admitted.guard,
        });
        Ok(Account {
            metadata,
            connection,
            check: selected.check,
            credential: selected.credential,
            relation: selected.relation,
        })
    }
}

pub(super) struct Connection {
    pub(super) account: ProviderAccount,
    outbound: gateway_core::account::AccountOutboundPolicy,
    pricing: Option<TokenPricing>,
    cooldowns: Arc<dyn ProviderCooldownPort>,
    _lease: Box<dyn ProviderLeaseGuard>,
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

    fn ensure_outbound(&self) -> Result<(), ProviderError> {
        if self.outbound.allows(self.account_id()) {
            Ok(())
        } else {
            Err(reject(Kind::NoEligibleAccount))
        }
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
