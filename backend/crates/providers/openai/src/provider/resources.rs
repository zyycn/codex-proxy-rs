//! OpenAI 固定资源归属，共用会话存储、到期策略与 OAuth 身份校验

use std::{sync::Arc, time::Duration};

use gateway_core::{
    account::{ProviderAccount, ProviderAccountId},
    policy::ClientApiKeyId,
    provider_ports::{
        ProviderSessionAffinityKey, ProviderSessionAffinityPort, ProviderStoreError,
        ProviderStoreErrorKind, ResourceUpdate,
    },
    routing::ProviderKind,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{
    CodexCredentialSelector, ProviderError, ProviderErrorKind, UpstreamSendState, provider_error,
};
use crate::{
    credential::{SESSION_AFFINITY_TIMEOUT, opaque_affinity_key},
    request_identity::oauth_identity_key,
};

#[derive(Deserialize)]
pub(super) struct FileReference {
    pub file_id: String,
    pub download_url: String,
}

#[derive(Clone)]
pub(super) struct ResourceBindings {
    provider: ProviderKind,
    affinity: Arc<dyn ProviderSessionAffinityPort>,
}

// 每次创建使用新版本，避免相同 ID 过期再创建后被旧请求续期、释放或覆盖
#[derive(Serialize, Deserialize)]
pub(super) struct Record<T> {
    revision: String,
    client: String,
    account: String,
    identity: String,
    pub data: T,
}

pub(super) struct Binding<T> {
    pub key: ProviderSessionAffinityKey,
    pub account: ProviderAccountId,
    pub raw: Vec<u8>,
    pub record: Record<T>,
}

impl<T> Binding<T> {
    pub fn owned_by(&self, key: &ClientApiKeyId) -> bool {
        self.record.client == key.as_str()
    }

    pub fn matches(&self, account: &ProviderAccount) -> bool {
        self.account == *account.id() && self.record.identity == oauth_identity_key(account)
    }

    pub fn identity(&self) -> &str {
        &self.record.identity
    }

    // 原地更新数据时沿用已核对的账号和客户端身份，换用新版本参与下一次比较
    pub fn encode_replacement(&mut self) -> Result<Vec<u8>, ProviderStoreError>
    where
        T: Serialize,
    {
        self.record.revision = Uuid::new_v4().to_string();
        serde_json::to_vec(&self.record).map_err(|_| invalid_record())
    }
}

pub(super) fn store_error(state: UpstreamSendState) -> ProviderError {
    provider_error(ProviderErrorKind::ProviderInfrastructureUnavailable, state)
        .with_retry_prohibited()
}

fn timeout_error(_: tokio::time::error::Elapsed) -> ProviderStoreError {
    ProviderStoreError::new(
        ProviderStoreErrorKind::Unavailable,
        "access pinned resource",
    )
}

fn invalid_record() -> ProviderStoreError {
    ProviderStoreError::new(
        ProviderStoreErrorKind::InvalidData,
        "decode pinned resource",
    )
}

impl ResourceBindings {
    pub fn new(selector: &CodexCredentialSelector) -> Self {
        let (provider, affinity) = selector.affinity_store();
        Self { provider, affinity }
    }

    pub fn key(
        &self,
        domain: &str,
        id: &str,
    ) -> Result<ProviderSessionAffinityKey, ProviderStoreError> {
        opaque_affinity_key(domain, id).ok_or_else(invalid_record)
    }

    pub fn encode<T: Serialize>(
        &self,
        account: &ProviderAccount,
        client: &ClientApiKeyId,
        data: T,
    ) -> Result<Vec<u8>, ProviderStoreError> {
        serde_json::to_vec(&Record {
            revision: Uuid::new_v4().to_string(),
            client: client.as_str().to_owned(),
            account: account.id().as_str().to_owned(),
            identity: oauth_identity_key(account),
            data,
        })
        .map_err(|_| invalid_record())
    }

    pub async fn load_raw(
        &self,
        key: &ProviderSessionAffinityKey,
    ) -> Result<Option<Vec<u8>>, ProviderStoreError> {
        let read = self.affinity.resources().load_resource(&self.provider, key);
        tokio::time::timeout(SESSION_AFFINITY_TIMEOUT, read)
            .await
            .map_err(timeout_error)?
    }

    pub async fn load<T: DeserializeOwned>(
        &self,
        domain: &str,
        id: &str,
    ) -> Result<Option<Binding<T>>, ProviderStoreError> {
        let key = opaque_affinity_key(domain, id).ok_or_else(invalid_record)?;
        let Some(raw) = self.load_raw(&key).await? else {
            return Ok(None);
        };
        let record: Record<T> = serde_json::from_slice(&raw).map_err(|_| invalid_record())?;
        let account =
            ProviderAccountId::new(record.account.clone()).map_err(|_| invalid_record())?;
        Ok(Some(Binding {
            key,
            account,
            raw,
            record,
        }))
    }

    pub async fn create<T: Serialize>(
        &self,
        domain: &str,
        id: &str,
        account: &ProviderAccount,
        client: &ClientApiKeyId,
        data: T,
        ttl: Duration,
    ) -> Result<(), ProviderError> {
        let failure = || store_error(UpstreamSendState::Sent);
        let key = self.key(domain, id).map_err(|_| failure())?;
        let value = self.encode(account, client, data).map_err(|_| failure())?;
        if !self
            .update(&key, ResourceUpdate::Create { value: &value, ttl })
            .await
            .map_err(|_| failure())?
        {
            return Err(failure());
        }
        Ok(())
    }

    pub async fn touch<T>(
        &self,
        owner: &Binding<T>,
        account: &ProviderAccount,
        ttl: Duration,
    ) -> Result<bool, ProviderError> {
        if !owner.matches(account) {
            return Ok(false);
        }
        self.update(
            &owner.key,
            ResourceUpdate::Touch {
                expected: &owner.raw,
                ttl,
            },
        )
        .await
        .map_err(|_| store_error(UpstreamSendState::NotSent))
    }

    pub async fn update(
        &self,
        key: &ProviderSessionAffinityKey,
        update: ResourceUpdate<'_>,
    ) -> Result<bool, ProviderStoreError> {
        let write = self
            .affinity
            .resources()
            .update_resource(&self.provider, key, update);
        tokio::time::timeout(SESSION_AFFINITY_TIMEOUT, write)
            .await
            .map_err(timeout_error)?
    }
}
