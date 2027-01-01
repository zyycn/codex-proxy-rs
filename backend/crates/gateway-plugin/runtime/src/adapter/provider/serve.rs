//! 将同一发布代次匹配到的 HTTP 或 WebSocket 端点交付给独立平台

use std::sync::Arc;

use gateway_core::{
    account::ProviderAccountId,
    engine::{
        AttemptContext,
        provider::{ProviderCallMetadata, ProviderStream},
        upstream_adapter::UpstreamAccountConnection,
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    operation::ProviderHttpRequest,
    routing::{EndpointMatch, ProviderCandidate},
    upstream::UpstreamTransport,
};
use gateway_plugin_sdk::call::provider::{
    EndpointAccount, EndpointCredential, EndpointRequest, ProviderEndpoint,
};
use secrecy::ExposeSecret;

use super::{PluginProvider, pricing::Pricing, registration, reject, stream};

impl PluginProvider {
    fn registered_endpoint(
        &self,
        matched: &EndpointMatch,
    ) -> Result<&ProviderEndpoint, ProviderError> {
        let endpoint = &matched.endpoint;
        self.registration
            .endpoints
            .iter()
            .find(|route| {
                route.method == endpoint.method
                    && route.path == endpoint.path
                    && route.websocket == endpoint.websocket
            })
            .filter(|route| registration::endpoint(route) == *endpoint)
            .ok_or_else(|| reject(Kind::Unsupported))
    }

    async fn task_account(
        &self,
        context: &AttemptContext,
        matched: &EndpointMatch,
        parameter: &str,
    ) -> Result<(ProviderAccountId, stream::BoundTask), ProviderError> {
        let task = matched
            .parameters
            .get(parameter)
            .ok_or_else(|| reject(Kind::InvalidRequest))?;
        let account = tokio::select! {
            biased;
            () = context.cancellation().cancelled() => return Err(reject(Kind::Cancelled)),
            () = context.deadline().wait() => return Err(reject(Kind::Timeout)),
            account = self.callbacks.endpoint_account(context.client_api_key_ref().as_str(),task) => account?,
        };
        let id = ProviderAccountId::new(account.account_id)
            .map_err(|_| reject(Kind::NoEligibleAccount))?;
        Ok((
            id,
            stream::BoundTask {
                task_id: task.clone(),
                version: account.version,
            },
        ))
    }

    pub(super) async fn serve(
        self: Arc<Self>,
        http: &ProviderHttpRequest,
        candidate: &ProviderCandidate,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let matched = http
            .matched_endpoint()
            .ok_or_else(|| reject(Kind::Unsupported))?;
        if matched.provider != self.provider
            || matched.upstream_model.as_ref() != candidate.upstream_model()
        {
            return Err(reject(Kind::PermissionDenied));
        }
        let route = self.registered_endpoint(matched)?;
        let model_id = candidate.upstream_model();
        let (model, price) = match (route.model.as_deref(), model_id) {
            (None, None) => (None, route.price.as_ref()),
            (Some(name), Some(id)) => {
                let (declared, model) = self
                    .model_for_operation(id, &route.operation)
                    .filter(|(declared, _)| name == "$model" || name == declared.id)
                    .ok_or_else(|| reject(Kind::Unsupported))?;
                (
                    Some((id, model)),
                    route.price.as_ref().or(declared.price.as_ref()),
                )
            }
            _ => return Err(reject(Kind::InvalidRequest)),
        };
        let pricing = Pricing::for_request(&context, self.provider.as_str(), model_id, price)?;
        let mut request = EndpointRequest {
            provider_id: self.provider.as_str().to_owned(),
            operation: route.operation.clone(),
            method: route.method.clone(),
            path: matched.path.clone(),
            parameters: matched.parameters.clone(),
            query: http.query().map(str::to_owned),
            headers: http
                .headers()
                .iter()
                .map(|header| (header.name().to_owned(), header.value().to_vec()))
                .collect(),
            websocket: route.websocket,
            client_key_id: context.client_api_key_ref().as_str().to_owned(),
            upstream_model: model_id.map(|id| id.as_str().to_owned()),
            account: None,
            price: pricing.price.clone(),
            streaming: http.payload().upload().is_some(),
        };
        let (metadata, context, authorization, connection) = match &route.account {
            EndpointAccount::None => {
                if context.required_account().is_some() {
                    return Err(reject(Kind::NoEligibleAccount));
                }
                let metadata = ProviderCallMetadata::without_account(
                    self.provider.clone(),
                    model_id.cloned(),
                    UpstreamTransport::new("plugin").map_err(|_| reject(Kind::Protocol))?,
                );
                (metadata, context, None, None)
            }
            account => {
                let bound = if let EndpointAccount::Bound { parameter } = account {
                    Some(self.task_account(&context, matched, parameter).await?)
                } else {
                    None
                };
                let selected = self
                    .admit_account(
                        &context,
                        candidate.account_scope(),
                        model,
                        None,
                        bound.as_ref().map(|(account, _)| account),
                        None,
                    )
                    .await?;
                let connection: Arc<dyn UpstreamAccountConnection> = selected.connection;
                request.account = Some(EndpointCredential {
                    account_id: connection.account_id().as_str().to_owned(),
                    credential_revision: connection.credential_revision().get(),
                    authentication_kind: connection.authentication_kind().to_owned(),
                    credential: serde_json::from_str(selected.credential.expose_secret())
                        .map_err(|_| reject(Kind::Protocol))?,
                });
                (
                    selected.metadata,
                    context.with_account_relation(selected.relation),
                    Some(stream::EndpointAuthorization {
                        check: selected.check,
                        bound: bound.map(|(_, task)| task),
                    }),
                    Some(connection),
                )
            }
        };
        let events = stream::serve(
            self,
            context,
            request,
            http.payload().clone(),
            authorization,
            pricing,
            connection.clone(),
        );
        Ok(ProviderStream::new(metadata, events, connection))
    }
}
