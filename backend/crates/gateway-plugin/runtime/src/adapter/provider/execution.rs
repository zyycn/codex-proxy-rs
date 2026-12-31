//! 把本代独立平台的模型、可用账号和执行绑定到同一次尝试

use std::{sync::Arc, time::Instant};

use async_trait::async_trait;
use gateway_core::{
    account::AccountHistorySnapshot,
    engine::{
        AttemptContext,
        provider::{
            Provider, ProviderCallMetadata, ProviderRequest, ProviderSelectionObservation,
            ProviderStream,
        },
        upstream_adapter::UpstreamAdapterInvocation,
    },
    error::{ProviderDiagnostic, ProviderError, ProviderErrorKind as Kind},
    operation::Operation,
    routing::{ProviderCatalogGeneration, ProviderModelCapabilities, UpstreamModelId},
    upstream::UpstreamTransport,
};
use gateway_plugin_sdk::call::provider::ProviderOperation;

use super::{PluginProvider, account::Connection, pricing::Pricing, reject};
use crate::adapter::upstream_adapter::{self, Endpoint, ManagedExecution, Origin, ProviderCall};

struct Call {
    provider: Arc<PluginProvider>,
    request: ProviderCall,
}

impl ManagedExecution for Call {
    fn endpoint(&self) -> Endpoint<'_> {
        let provider = self.provider.as_ref();
        Endpoint {
            origin: Origin::Provider(&self.request),
            instance_id: &provider.instance_id,
            protocol: &provider.registration.protocol,
            transport: provider
                .registration
                .upstream
                .as_ref()
                .map(|upstream| upstream.transport),
            session: &provider.session,
            callbacks: &provider.callbacks,
            target: provider.target.as_ref(),
            connections: &provider.connections,
        }
    }
}

#[async_trait]
impl Provider for PluginProvider {
    fn name(&self) -> &str {
        self.provider.as_str()
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::new(self.catalog_revision)
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        self.registration
            .models
            .iter()
            .zip(&self.models)
            .map(|(declared, model)| {
                let upstream = UpstreamModelId::new(declared.upstream_model.clone())
                    .map_err(|_| reject(Kind::Protocol))?;
                Ok(
                    ProviderModelCapabilities::new(upstream, model.capabilities.clone())
                        .with_presentation(model.presentation.clone())
                        .with_catalog_accounts(model.accounts.clone()),
                )
            })
            .collect()
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if !self.session.is_ready() {
            return Err(reject(Kind::Unavailable));
        }
        if context.extension_scope().contains(&self.instance_id)
            || request.candidate().provider() != &self.provider
        {
            return Err(reject(Kind::PermissionDenied));
        }
        let (operation, session) = match request.operation() {
            Operation::Generate(request) => {
                (ProviderOperation::Generate, request.client_session_id())
            }
            Operation::GenerateImage(_) => (ProviderOperation::GenerateImage, None),
            Operation::Search(_) => (ProviderOperation::Search, None),
            Operation::CountTokens(_) => (ProviderOperation::CountTokens, None),
            _ => return Err(reject(Kind::Unsupported)),
        };
        if request.operation().protocol() != self.registration.protocol
            || request
                .operation()
                .provider_session_state(self.name())
                .is_some()
            || context.continuation().is_some()
        {
            return Err(reject(Kind::Unsupported));
        }
        let model_id = request
            .candidate()
            .upstream_model()
            .ok_or_else(|| reject(Kind::Unsupported))?;
        let requirements = request.operation().capability_requirements();
        let (declared, model) = self
            .registration
            .models
            .iter()
            .zip(&self.models)
            .find(|(declared, _)| {
                declared.upstream_model == model_id.as_str()
                    && declared.operations.contains(&operation)
            })
            .filter(|(_, model)| {
                model
                    .capabilities
                    .match_requirements(&requirements)
                    .is_some()
            })
            .ok_or_else(|| reject(Kind::Unsupported))?;
        let pricing = Pricing::resolve(
            declared.price.as_ref(),
            context
                .pricing()
                .get(self.name())
                .and_then(|prices| prices.get(model_id.as_str())),
        )?;
        if context.requires_pricing() && pricing.price.is_none() {
            return Err(reject(Kind::RequestPolicyDenied).with_diagnostic(
                ProviderDiagnostic::new("使用有预算限制的密钥前，请先配置此模型的价目")
                    .with_classification("pricing", "provider_price_missing"),
            ));
        }
        let start = Instant::now();
        let admitted = self
            .select_account(
                &context,
                request.candidate().account_scope(),
                model_id,
                model,
                session,
            )
            .await?;
        let selected = admitted.value;
        let account_id = selected.account.id().clone();
        let metadata = ProviderCallMetadata::new(
            self.provider.clone(),
            model_id.clone(),
            account_id.clone(),
            UpstreamTransport::new(
                self.registration
                    .upstream
                    .as_ref()
                    .map_or("plugin", |upstream| upstream.transport.as_str()),
            )
            .map_err(|_| reject(Kind::Protocol))?,
        )
        .with_credential_revision(selected.account.revision())
        .with_account_snapshot(Some(AccountHistorySnapshot::from_account(
            &selected.account,
        )))
        .with_selection_observation(ProviderSelectionObservation::new(
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            selected.capacity,
        ));
        let context = context.with_account_relation(selected.relation);
        let connection = Arc::new(Connection {
            account: selected.account,
            pricing: pricing.tokens,
            cooldowns: Arc::clone(&self.cooldowns),
            _lease: admitted.guard,
        });
        let provider = self.provider.clone();
        let call = Arc::new(Call {
            provider: self,
            request: ProviderCall {
                check: selected.check,
                operation,
                credential: selected.credential,
                price: pricing.price,
                multiplier_bps: pricing.multiplier_bps,
            },
        });
        context
            .clone()
            .execute_middleware(
                request.operation().clone(),
                provider,
                Some(model_id.as_str().to_owned()),
                account_id,
                Box::new(move |operation, headers| {
                    Box::pin(async move {
                        if operation.capability_requirements() != requirements {
                            return Err(reject(Kind::InvalidRequest));
                        }
                        let events = upstream_adapter::execute(
                            call,
                            UpstreamAdapterInvocation {
                                operation,
                                headers,
                                context,
                                metadata: metadata.clone(),
                                account: connection.clone(),
                            },
                        );
                        Ok(ProviderStream::new(metadata, events, connection))
                    })
                }),
            )
            .await
    }
}
