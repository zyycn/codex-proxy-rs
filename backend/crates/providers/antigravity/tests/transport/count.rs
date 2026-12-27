//! AICode 在发送上游请求前拒绝输入计数

use super::aicode_client;
use gateway_core::{error::ProviderErrorKind, upstream::UpstreamSendState};
use wiremock::MockServer;

#[tokio::test]
async fn aicode_count_is_unsupported_without_contacting_the_upstream() {
    let server = MockServer::start().await;
    let client = aicode_client(&server.uri().parse().unwrap());
    let error = client
        .count_tokens(
            "token",
            br#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::Unsupported);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(server.received_requests().await.unwrap().is_empty());
}
