//! 文件直传、确认回执与按 Key 和账号隔离的视频读取

use std::time::Duration;

use gateway_core::{
    account::ProviderAccount, error::ProviderError, policy::ClientApiKeyId,
    provider_ports::ResourceUpdate, routing::PublicModelId, upstream::UpstreamSendState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::resources::{Binding, FileReference, ResourceBindings, store_error};
use super::{allowlist::Connector, invalid, protocol};

const FILE_DOMAIN: &str = "video-file";

#[derive(Deserialize)]
struct MetadataArgs {
    path: FileReference,
}

#[derive(Deserialize)]
struct ViewArgs {
    source_ref: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct FileState {
    #[serde(default)]
    pub(super) connector: Connector,
    model: Option<String>,
    download_hash: Option<[u8; 32]>,
}

impl FileState {
    pub(super) fn model(&self) -> Result<Option<PublicModelId>, ProviderError> {
        self.model
            .clone()
            .map(PublicModelId::new)
            .transpose()
            .map_err(|_| store_error(UpstreamSendState::NotSent))
    }
}

pub(super) type FileOwner = Binding<FileState>;

pub(super) fn unavailable() -> ProviderError {
    ProviderError::invalid_request("The media file is unavailable for this client.")
        .with_request_details("video_file_unavailable", Some("file_id"))
}

fn valid_id(id: &str) -> bool {
    // 上传确认会把 ID 拼入上游 URL，只接受单个路径段
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl ResourceBindings {
    pub(super) async fn lookup_file(
        &self,
        id: &str,
        key: &ClientApiKeyId,
    ) -> Result<FileOwner, ProviderError> {
        if !valid_id(id) {
            return Err(unavailable());
        }
        self.load(FILE_DOMAIN, id)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
            .filter(|owner| owner.owned_by(key))
            .ok_or_else(unavailable)
    }

    pub(super) async fn confirmed_file(
        &self,
        path: &FileReference,
        key: &ClientApiKeyId,
    ) -> Result<FileOwner, ProviderError> {
        let owner = self.lookup_file(&path.file_id, key).await?;
        if owner.record.data.download_hash != Some(Sha256::digest(&path.download_url).into()) {
            return Err(unavailable());
        }
        Ok(owner)
    }
    pub(super) async fn video_metadata(
        &self,
        args: &str,
        key: &ClientApiKeyId,
    ) -> Result<FileOwner, ProviderError> {
        let MetadataArgs { path } = serde_json::from_str(args).map_err(|_| invalid())?;
        self.confirmed_file(&path, key).await
    }

    pub(super) async fn video_view(
        &self,
        args: &str,
        key: &ClientApiKeyId,
    ) -> Result<FileOwner, ProviderError> {
        let ViewArgs { source_ref } = serde_json::from_str(args).map_err(|_| invalid())?;
        let file_id = source_ref.strip_prefix("sediment://").ok_or_else(invalid)?;
        let owner = self.lookup_file(file_id, key).await?;
        if owner.record.data.download_hash.is_none() {
            return Err(unavailable());
        }
        Ok(owner)
    }

    pub(super) async fn record_upload(
        &self,
        account: &ProviderAccount,
        key: &ClientApiKeyId,
        ttl: Duration,
        body: &[u8],
        model: Option<&PublicModelId>,
        connector: Connector,
    ) -> Result<(), ProviderError> {
        let value: Value = serde_json::from_slice(body).map_err(|_| protocol())?;
        let id = value["file_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(protocol)?;
        if !value["upload_url"]
            .as_str()
            .is_some_and(|url| !url.is_empty())
        {
            return Err(protocol());
        }
        self.create(
            FILE_DOMAIN,
            id,
            account,
            key,
            FileState {
                connector,
                model: model.map(|m| m.as_str().to_owned()),
                download_hash: None,
            },
            ttl,
        )
        .await
    }

    pub(super) async fn record_confirmation(
        &self,
        owner: &mut FileOwner,
        body: &[u8],
    ) -> Result<(), ProviderError> {
        let value: Value = serde_json::from_slice(body).map_err(|_| protocol())?;
        if value["status"] == "success" {
            let url = value["download_url"]
                .as_str()
                .filter(|url| !url.is_empty())
                .ok_or_else(protocol)?;
            owner.record.data.download_hash = Some(Sha256::digest(url).into());
            let value = serde_json::to_vec(&owner.record).map_err(|_| protocol())?;
            let update = ResourceUpdate::Replace {
                expected: &owner.raw,
                value: &value,
            };
            if !matches!(self.update(&owner.key, update).await, Ok(true)) {
                return Err(store_error(UpstreamSendState::Sent));
            }
        }

        Ok(())
    }
}
