//! 验证互联上游的限流等待提示

use std::time::Duration;

use gateway_admin::ports::peer::{PeerConnection, PeerTransport};
use gateway_core::{
    account::{CredentialRevision, ProviderAccount, ProviderAccountId, UpstreamInfoFailure},
    routing::ProviderKind,
};
use gateway_host::peer::HttpPeerTransport;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn peer_rate_limit_preserves_elapsed_dates_and_bounds_long_delays() {
    let account = ProviderAccount::new(
        ProviderAccountId::new("acct_peer").unwrap(),
        ProviderKind::new("test").unwrap(),
        "peer".into(),
        None,
        "api_key".into(),
        CredentialRevision::new(1).unwrap(),
        None,
    );
    let transport = HttpPeerTransport::with_client_builder(|builder| builder.no_proxy().build());
    for (header, seconds) in [("Sun Nov  6 08:49:37 1994", 0), ("100000", 86400)] {
        let server = MockServer::start().await;
        Mock::given(path("/cpr/link"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", header))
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
        assert_eq!(failure.kind, UpstreamInfoFailure::RateLimited);
        assert_eq!(failure.retry_after, Some(Duration::from_secs(seconds)));
    }
}
