//! 有界复用账号隔离的 HTTP 客户端；令牌、许可证与系统指令仍按本次请求构造

use std::{collections::VecDeque, sync::Mutex};

use gateway_core::{
    account::{
        AccountOutboundPolicy, CredentialRevision, OutboundProxy, ProviderAccount,
        ProviderAccountId,
    },
    engine::middleware::MiddlewareHeader,
    error::{ProviderError, ProviderErrorKind},
};
use gateway_egress::AccountEgress;
use reqwest::Client;
use url::Url;

use super::{GenAiClient, OAuthClient, routing::ScopeCooldown, unsent};
use crate::profile::ClientProfile;

const MAX_CACHED_CLIENTS: usize = 64;

#[derive(PartialEq, Eq)]
struct Identity {
    account: ProviderAccountId,
    revision: CredentialRevision,
    proxy: Option<OutboundProxy>,
    client: ClientIdentity,
}

#[derive(PartialEq, Eq)]
enum ClientIdentity {
    GenAi(Vec<bytes::Bytes>),
    Profile(String),
    Passthrough(Vec<bytes::Bytes>),
}

#[derive(Clone)]
struct PooledClient {
    http: Client,
    cooldown: ScopeCooldown,
}

#[derive(Default)]
pub(crate) struct ClientPool {
    clients: Mutex<VecDeque<(Identity, PooledClient)>>,
}

impl ClientPool {
    pub(crate) fn client(
        &self,
        policy: AccountOutboundPolicy,
        origin: &Url,
        account: &ProviderAccount,
        profile: &ClientProfile,
        headers: &[MiddlewareHeader],
    ) -> Result<OAuthClient, ProviderError> {
        let client = self.http_client(account, Some(profile), headers)?;
        // 系统提示不缓存，画像只修改提示词时也立即使用本次冻结值
        OAuthClient::new(
            origin,
            client.http,
            AccountEgress::bind(policy, account.id()),
            profile,
            account.auto_use_quota_credits(),
            client.cooldown,
        )
    }

    pub(crate) fn genai(
        &self,
        policy: AccountOutboundPolicy,
        base_url: Url,
        account: &ProviderAccount,
        headers: &[MiddlewareHeader],
    ) -> Result<GenAiClient, ProviderError> {
        Ok(GenAiClient::with_client(
            base_url,
            self.http_client(account, None, headers)?.http,
            AccountEgress::bind(policy, account.id()),
        ))
    }

    fn http_client(
        &self,
        account: &ProviderAccount,
        profile: Option<&ClientProfile>,
        headers: &[MiddlewareHeader],
    ) -> Result<PooledClient, ProviderError> {
        let incoming_user_agent = || {
            headers
                .iter()
                .filter(|header| header.name().eq_ignore_ascii_case("user-agent"))
                .map(|header| header.value().clone())
                .collect()
        };
        let identity = Identity {
            account: account.id().clone(),
            revision: account.revision(),
            proxy: account.outbound_proxy().cloned(),
            client: match profile {
                None => ClientIdentity::GenAi(incoming_user_agent()),
                Some(profile) if profile.passthrough => {
                    ClientIdentity::Passthrough(incoming_user_agent())
                }
                Some(profile) => ClientIdentity::Profile(profile.user_agent()),
            },
        };
        let mut clients = self
            .clients
            .lock()
            .map_err(|_| unsent(ProviderErrorKind::ProviderInfrastructureUnavailable))?;
        let existing = clients
            .iter()
            .position(|(key, _)| key == &identity)
            .and_then(|index| clients.remove(index));
        let client = if let Some((_, client)) = existing {
            client
        } else {
            let http = match profile {
                Some(profile) => super::client::build_client(account.outbound_proxy(), profile)?,
                None => GenAiClient::build_client(account.outbound_proxy())?,
            };
            PooledClient {
                http,
                cooldown: ScopeCooldown::default(),
            }
        };
        clients.push_back((identity, client.clone()));
        if clients.len() > MAX_CACHED_CLIENTS {
            clients.pop_front();
        }
        drop(clients);
        Ok(client)
    }
}
