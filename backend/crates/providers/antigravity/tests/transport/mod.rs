//! AICode HTTP 与原生协议合同测试

use crate::{
    profile::{self, ReleaseService},
    transport::AiCodeClient,
};

mod aicode;
mod client;
mod count;
mod pool;
mod request;
mod routing;
mod signatures;
mod tool_ids;

fn aicode_client(origin: &url::Url) -> AiCodeClient {
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    AiCodeClient::new(origin, None, &profile).unwrap()
}

// 叶子协议测试独立构造客户端，服务路径统一经过账号连接池
impl crate::transport::AiCodeClient {
    pub(crate) fn new(
        origin: &url::Url,
        proxy: Option<&gateway_core::account::OutboundProxy>,
        profile: &crate::profile::ClientProfile,
    ) -> Result<Self, gateway_core::error::ProviderError> {
        crate::transport::ClientPool::default()
            .client(
                Default::default(),
                origin,
                &client_account(proxy),
                profile,
                &[],
            )
            .map(|client| client.aicode)
    }
}
impl crate::transport::GenAiClient {
    pub(crate) fn new(
        base_url: url::Url,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<Self, gateway_core::error::ProviderError> {
        crate::transport::ClientPool::default().genai(
            Default::default(),
            base_url,
            &client_account(proxy),
            &[],
        )
    }
}

fn client_account(
    proxy: Option<&gateway_core::account::OutboundProxy>,
) -> gateway_core::account::ProviderAccount {
    gateway_core::account::ProviderAccount::new(
        gateway_core::account::ProviderAccountId::new("acct_transport").unwrap(),
        gateway_core::routing::ProviderKind::new("antigravity").unwrap(),
        "Transport".into(),
        None,
        "oauth".into(),
        gateway_core::account::CredentialRevision::new(1).unwrap(),
        None,
    )
    .with_outbound_proxy(proxy.cloned())
}
