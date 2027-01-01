//! 互联请求复用账号出口和证书策略，重定向不会携带密钥跨站点转发

use std::{sync::Arc, time::Duration};

use futures::StreamExt as _;
use gateway_admin::ports::peer::{PeerConnection, PeerFetchFailure, PeerTransport};
use gateway_core::account::{AccountOutboundPolicy, ProviderAccount};
use gateway_egress::AccountEgress;
use gateway_protocol::peer::MAX_RESPONSE_BYTES as BODY_LIMIT;
use secrecy::ExposeSecret as _;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

type ClientBuilder = dyn Fn(reqwest::ClientBuilder) -> Result<reqwest::Client, ()> + Send + Sync;

/// 组合根注入证书策略；出口、超时、重定向和响应上限由 Host 统一执行
pub struct HttpPeerTransport {
    build_client: Arc<ClientBuilder>,
    policy: AccountOutboundPolicy,
}

impl HttpPeerTransport {
    pub fn with_client_builder<F, E>(policy: AccountOutboundPolicy, build: F) -> Self
    where
        F: Fn(reqwest::ClientBuilder) -> Result<reqwest::Client, E> + Send + Sync + 'static,
    {
        Self {
            policy,
            build_client: Arc::new(move |builder| build(builder).map_err(|_| ())),
        }
    }
}

#[async_trait::async_trait]
impl PeerTransport for HttpPeerTransport {
    async fn fetch(
        &self,
        account: &ProviderAccount,
        authentication: &PeerConnection,
    ) -> Result<Vec<u8>, PeerFetchFailure> {
        let builder = gateway_egress::http_client(account.outbound_proxy())
            .map_err(|_| PeerFetchFailure::Unavailable)?
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(REQUEST_TIMEOUT);
        let client = (self.build_client)(builder).map_err(|_| PeerFetchFailure::Unavailable)?;
        let request = client
            .get(format!(
                "{}/cpr/link",
                authentication.base_url.trim_end_matches('/')
            ))
            .bearer_auth(authentication.bearer_token.expose_secret())
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| PeerFetchFailure::Unavailable)?;
        let response = AccountEgress::bind(self.policy.clone(), account.id())
            .execute(client.execute(request))
            .await
            .map_err(|_| PeerFetchFailure::Unavailable)?
            .map_err(|_| PeerFetchFailure::Unavailable)?;
        if !response.status().is_success() {
            let status = response.status();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(gateway_protocol::http::parse_retry_after_seconds)
                .map(Duration::from_secs);
            let body = if status == reqwest::StatusCode::FORBIDDEN {
                read_body(response).await.unwrap_or_default()
            } else {
                Vec::new()
            };
            return Err(PeerFetchFailure::Http {
                status: status.as_u16(),
                retry_after,
                body,
            });
        }
        read_body(response).await
    }
}

async fn read_body(response: reqwest::Response) -> Result<Vec<u8>, PeerFetchFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > BODY_LIMIT as u64)
    {
        return Err(PeerFetchFailure::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| PeerFetchFailure::Unavailable)?;
        if bytes.len().saturating_add(chunk.len()) > BODY_LIMIT {
            return Err(PeerFetchFailure::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
