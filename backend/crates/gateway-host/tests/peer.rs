//! 验证互联传输保留 HTTP 状态、限流提示和有界错误正文

use std::time::Duration;

use gateway_admin::ports::peer::{PeerConnection, PeerFetchFailure, PeerTransport};
use gateway_core::{
    account::{CredentialRevision, ProviderAccount, ProviderAccountId},
    routing::ProviderKind,
};
use gateway_host::peer::HttpPeerTransport;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn peer_transport_preserves_retry_after_and_bounded_forbidden_body() {
    let account = ProviderAccount::new(
        ProviderAccountId::new("acct_peer").unwrap(),
        ProviderKind::new("test").unwrap(),
        "peer".into(),
        None,
        "api_key".into(),
        CredentialRevision::new(1).unwrap(),
        None,
    );
    let transport = HttpPeerTransport::with_client_builder(Default::default(), |builder| {
        builder.no_proxy().build()
    });
    let forbidden = br#"{"error":{"code":"peer_sharing_disabled"}}"#;
    for (response, expected_status, seconds, expected_body) in [
        (
            ResponseTemplate::new(429).insert_header("retry-after", "Sun Nov  6 08:49:37 1994"),
            429,
            Some(0),
            &[][..],
        ),
        (
            ResponseTemplate::new(429).insert_header("retry-after", "100000"),
            429,
            Some(100000),
            &[],
        ),
        (
            ResponseTemplate::new(403).set_body_bytes(forbidden.to_vec()),
            403,
            None,
            forbidden.as_slice(),
        ),
        (
            ResponseTemplate::new(403).set_body_bytes(vec![
                0;
                gateway_protocol::peer::MAX_RESPONSE_BYTES
                    + 1
            ]),
            403,
            None,
            &[],
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/cpr/link"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let failure = transport
            .fetch(
                &account,
                &PeerConnection {
                    base_url: server.uri(),
                    bearer_token: "test".into(),
                },
            )
            .await
            .unwrap_err();
        let PeerFetchFailure::Http {
            status,
            retry_after,
            body,
        } = failure
        else {
            panic!("应保留 HTTP 错误状态");
        };
        assert_eq!(status, expected_status);
        assert_eq!(retry_after, seconds.map(Duration::from_secs));
        assert_eq!(body, expected_body);
    }
}
