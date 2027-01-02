//! 真实执行服务处理合成请求；本地 Provider 按请求冻结的策略选号并产生标准用量流。

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream;
use gateway_core::{
    account::{
        AccountCandidate, AccountEligibilityPolicy, AccountSelectionContext, AccountSelector,
    },
    engine::{
        AttemptContext,
        authentication::ClientAuthenticationRequest,
        execution::{
            AuthenticatedClient, ClientTransport, DefaultExecutionService,
            ExecutionRequestMetadata, ExecutionService, StartExecution,
        },
        provider::{
            Provider, ProviderCallMetadata, ProviderRegistry, ProviderRequest, ProviderStream,
        },
    },
    error::ProviderError,
    event::{GatewayEvent, ResponseMeta},
    operation::{GenerateRequest, Operation, ProtocolPayload},
    routing::{
        ProviderCatalogGeneration, ProviderModelCapabilities, PublicModelId, UpstreamModelId,
    },
    runtime::RuntimeSnapshotHandle,
    upstream::UpstreamTransport,
};
use serde_json::json;

use super::{
    ports::Memory,
    pricing,
    snapshot::{KEY, NATIVE_MODEL, capabilities},
};

pub struct LocalProvider(pub Arc<[AccountCandidate]>);

#[async_trait]
impl Provider for LocalProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(vec![ProviderModelCapabilities::new(
            UpstreamModelId::new(NATIVE_MODEL).unwrap(),
            capabilities(),
        )])
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let candidate = request.candidate();
        let mut selection = AccountSelectionContext::new(
            context.account_selection_policy(),
            AccountEligibilityPolicy::Enforce,
        );
        selection.account_scope = Some(candidate.account_scope().clone());
        let chosen = AccountSelector.select(&self.0, &selection).unwrap();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            chosen.candidate().account.id().clone(),
            UpstreamTransport::new("http_sse").unwrap(),
        );
        let response = ResponseMeta::new("resp_benchmark", NATIVE_MODEL);
        let usage = pricing::usage();
        let price = pricing::calculated(&usage);
        let events = [
            GatewayEvent::Started(response.clone()),
            GatewayEvent::Usage(usage),
            GatewayEvent::CalculatedCost(price),
            GatewayEvent::Completed(response),
        ];
        Ok(ProviderStream::new(
            metadata,
            stream::iter(events.map(|event| Ok(event.into()))),
            (),
        ))
    }
}

pub fn service(
    snapshots: RuntimeSnapshotHandle,
    providers: ProviderRegistry,
    memory: &Arc<Memory>,
) -> DefaultExecutionService {
    DefaultExecutionService::new(
        snapshots,
        memory.clone(),
        providers,
        memory.clone(),
        memory.clone(),
        memory.clone(),
        memory.clone(),
    )
    .with_budget(memory.clone())
}

pub async fn authenticate(service: &DefaultExecutionService) -> AuthenticatedClient {
    service
        .authenticate_request(ClientAuthenticationRequest::bearer(KEY).unwrap())
        .await
        .unwrap()
}

pub fn operation() -> Operation {
    let payload = json!({
        "model": NATIVE_MODEL,
        "input": [{"type": "message", "role": "user", "content": "ping"}],
    });
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", payload.as_object().unwrap().clone()).unwrap(),
    ))
}

pub async fn execute(service: &DefaultExecutionService, operation: Operation) {
    let mut started = service
        .start(StartExecution {
            client: authenticate(service).await,
            public_model: PublicModelId::new(NATIVE_MODEL).unwrap(),
            operation,
            metadata: ExecutionRequestMetadata {
                protocol: "openai".into(),
                endpoint: "/v1/responses".into(),
                transport: ClientTransport::HttpJson,
                stream: false,
                client_ip: None,
                user_agent: None,
                previous_response_id: None,
            },
        })
        .await
        .unwrap();
    started.session.collect_uncommitted().await.unwrap();
    started.session.commit_downstream(Some(200)).await.unwrap();
    assert!(started.session.next_event().await.unwrap().is_none());
    assert!(started.session.is_finalized());
    started.session.detach_finalize().await;
}
