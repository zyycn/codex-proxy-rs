//! AICode 不提供旧 CountTokens RPC；不能发出伪造调用或发布计数能力。

use crate::{profile::Selection, support::Fixture, transport::AiCodeClient};
use gateway_core::{
    engine::provider::Provider, error::ProviderErrorKind, upstream::UpstreamSendState,
};
use wiremock::MockServer;

#[tokio::test]
async fn aicode_count_is_unsupported_without_contacting_the_upstream() {
    let server = MockServer::start().await;
    let client = AiCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &Selection::default().resolve("2.43.0", None),
    )
    .unwrap();
    let error = client
        .count_tokens("token", br#"{"contents":[]}"#, &[])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::Unsupported);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(server.received_requests().await.unwrap().is_empty());
    let fixture = Fixture::new(&server.uri());
    let capabilities = fixture.provider.query_model_capabilities().await.unwrap();
    assert!(!capabilities.is_empty());
}
