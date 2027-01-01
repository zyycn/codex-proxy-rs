//! 动态端点的代次注册、入口分派和传输生命周期

mod http;
mod websocket;

use std::sync::Arc;

use gateway_core::{
    engine::execution::AuthenticatedClient,
    routing::{
        ContributedModel, ContributedProvider, EndpointRegistry, ModelCapabilities,
        ProviderEndpoint, ProviderKind, PublicModelId, UpstreamModelId,
        extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    },
};

const BODY_LIMIT: usize = 16 * 1024;

struct Lease {
    provider: ContributedProvider,
    model: ContributedModel,
    endpoints: EndpointRegistry,
}

impl ExtensionSetLease for Lease {
    fn is_ready(&self) -> bool {
        true
    }
    fn providers(&self) -> &[ContributedProvider] {
        std::slice::from_ref(&self.provider)
    }
    fn models(&self) -> &[ContributedModel] {
        std::slice::from_ref(&self.model)
    }
    fn endpoints(&self) -> Option<&EndpointRegistry> {
        Some(&self.endpoints)
    }
}

fn endpoint_client(key: &str, endpoint: ProviderEndpoint) -> AuthenticatedClient {
    let provider = ProviderKind::new("p-echo").unwrap();
    let model = ContributedModel {
        id: PublicModelId::new("p-echo/render").unwrap(),
        provider: provider.clone(),
        protocol: "custom".into(),
        owner: "echo".into(),
        capabilities: ModelCapabilities::new(Default::default(), None)
            .with_endpoint_operations([endpoint.operation.clone()]),
        accounts: Default::default(),
        presentation: Default::default(),
    };
    let lease = Lease {
        provider: ContributedProvider {
            owner: model.owner.clone(),
            plugin_id: "test.echo".into(),
            provider: provider.clone(),
            models: [(
                model.id.clone(),
                UpstreamModelId::new("echo-upstream").unwrap(),
            )]
            .into(),
        },
        model,
        endpoints: EndpointRegistry::new([(provider, endpoint)]).unwrap(),
    };
    let snapshot = super::snapshot(key, "openai");
    let settings = snapshot
        .settings()
        .clone()
        .with_responses_max_decompressed_body_bytes(BODY_LIMIT as u64)
        .with_model_mappings([("render-alias".into(), "p-echo/render".into())].into());
    let snapshot = snapshot
        .with_settings(&settings)
        .unwrap()
        .with_extensions(Some(ExtensionSetReference::new(
            ExtensionSetId::new("echo".into()).unwrap(),
            Arc::new(lease),
        )));
    super::authenticated_client_from_snapshot(key, snapshot)
}
