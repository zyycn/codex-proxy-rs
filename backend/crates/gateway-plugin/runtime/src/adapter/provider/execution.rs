//! 把本代独立平台的模型、可用账号和执行绑定到同一次尝试

use std::sync::Arc;

use async_trait::async_trait;
use gateway_core::{
    engine::{
        AttemptContext,
        provider::{Provider, ProviderRequest, ProviderStream},
        upstream_adapter::UpstreamAdapterInvocation,
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    operation::Operation,
    routing::{
        ContributedModel, ProviderCatalogGeneration, ProviderModelCapabilities, UpstreamModelId,
    },
};
use gateway_plugin_sdk::call::provider::{OperationId, ProviderModel};

use super::{PluginProvider, pricing::Pricing, reject};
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

impl PluginProvider {
    pub(super) fn model_for_operation(
        &self,
        id: &UpstreamModelId,
        operation: &OperationId,
    ) -> Option<(&ProviderModel, &ContributedModel)> {
        self.registration
            .models
            .iter()
            .zip(&self.models)
            .find(|(declared, _)| {
                declared.upstream_model == id.as_str() && declared.operations.contains(operation)
            })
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
                        .with_shared_catalog_accounts(Arc::clone(&model.accounts)),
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
        if context.continuation().is_some() {
            return Err(reject(Kind::Unsupported));
        }
        let (operation, session) = match request.operation() {
            Operation::ProviderHttp(http) => {
                return self.serve(http, request.candidate(), context).await;
            }
            Operation::Generate(request) => (OperationId::GENERATE, request.client_session_id()),
            Operation::GenerateImage(_) => (OperationId::GENERATE_IMAGE, None),
            Operation::Search(_) => (OperationId::SEARCH, None),
            Operation::CountTokens(_) => (OperationId::COUNT_TOKENS, None),
            _ => return Err(reject(Kind::Unsupported)),
        };
        if request.operation().protocol() != self.registration.protocol
            || request
                .operation()
                .provider_session_state(self.name())
                .is_some()
        {
            return Err(reject(Kind::Unsupported));
        }
        let operation = OperationId::new(operation).map_err(|_| reject(Kind::Protocol))?;
        let model_id = request
            .candidate()
            .upstream_model()
            .ok_or_else(|| reject(Kind::Unsupported))?;
        let requirements = request.operation().capability_requirements();
        let (declared, model) = self
            .model_for_operation(model_id, &operation)
            .filter(|(_, model)| {
                model
                    .capabilities
                    .match_requirements(&requirements)
                    .is_some()
            })
            .ok_or_else(|| reject(Kind::Unsupported))?;
        let pricing = Pricing::for_request(
            &context,
            self.name(),
            Some(model_id),
            declared.price.as_ref(),
        )?;
        let selected = self
            .admit_account(
                &context,
                request.candidate().account_scope(),
                Some((model_id, model)),
                session,
                None,
                pricing.tokens,
            )
            .await?;
        let context = context.with_account_relation(selected.relation);
        let connection = selected.connection;
        let account_id = connection.account.id().clone();
        let metadata = selected.metadata;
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
