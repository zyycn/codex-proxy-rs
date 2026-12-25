//! 工具准入策略，发现和直调使用同一规则，准入后的调用携带已验证的资源

use std::time::Duration;

use gateway_core::{
    account::{GroupPermissions, ProviderAccount, ProviderAccountId},
    error::ProviderError,
    policy::ClientApiKeyId,
    routing::PublicModelId,
};
use gateway_protocol::openai::mcp;
use serde_json::Value;

use super::super::resources::ResourceBindings;
use super::{
    allowlist::{Rule, Tool},
    files::{FileOwner, unavailable},
    invalid,
    sound::{self, SoundCall},
};
use crate::credential::MediaAccess;
use crate::transport::client::McpPreflight;

pub(super) fn discovery_filter(
    account: &ProviderAccount,
    permissions: GroupPermissions,
) -> Box<mcp::ToolFilter> {
    let paid = MediaAccess::PaidOAuth.allows(account);
    Box::new(move |definition| {
        let Some(tool) = Tool::lookup(definition.name) else {
            return false;
        };
        let connector = tool.connector();
        if connector.authorize(permissions).is_err()
            || (connector.access() == MediaAccess::PaidOAuth && !paid)
            || definition.connector.is_some_and(|id| id != connector.id())
        {
            return false;
        }
        match tool.rule {
            Rule::VideoMetadata | Rule::VideoView => true,
            Rule::Sound(rule) => sound::restrict_schema(rule, definition.schema),
        }
    })
}

pub(super) struct CheckedCall {
    pub id: Value,
    pub tool: Tool,
    guard: Guard,
}

enum Guard {
    Video(FileOwner),
    Sound {
        call: Box<SoundCall>,
        file: Option<FileOwner>,
    },
}

impl CheckedCall {
    pub(super) async fn prepare(
        id: Value,
        name: &str,
        args: &str,
        resources: &ResourceBindings,
        key: &ClientApiKeyId,
        permissions: GroupPermissions,
    ) -> Result<Self, ProviderError> {
        let tool = Tool::lookup(name).ok_or_else(invalid)?;
        tool.connector()
            .authorize(permissions)
            .map_err(ProviderError::group_feature_denied)?;
        let guard = match tool.rule {
            Rule::VideoMetadata => Guard::Video(resources.video_metadata(args, key).await?),
            Rule::VideoView => Guard::Video(resources.video_view(args, key).await?),
            Rule::Sound(rule) => {
                let (call, file) = SoundCall::prepare(rule, args, resources, key).await?;
                Guard::Sound {
                    call: Box::new(call),
                    file,
                }
            }
        };
        Ok(Self { id, tool, guard })
    }

    fn file(&self) -> Option<&FileOwner> {
        match &self.guard {
            Guard::Video(file) => Some(file),
            Guard::Sound { file, .. } => file.as_ref(),
        }
    }

    pub(super) fn model(&self) -> Result<Option<PublicModelId>, ProviderError> {
        match self.file() {
            Some(file) => file.record.data.model(),
            None => Ok(None),
        }
    }

    pub(super) fn owner(&self) -> Option<&ProviderAccountId> {
        match &self.guard {
            Guard::Video(file) => Some(&file.account),
            Guard::Sound { call, file } => {
                file.as_ref().map(|f| &f.account).or_else(|| call.owner())
            }
        }
    }

    pub(super) async fn admit(
        &self,
        resources: &ResourceBindings,
        account: &ProviderAccount,
        ttl: Duration,
    ) -> Result<(), ProviderError> {
        if let Guard::Sound { call, .. } = &self.guard {
            call.admit(resources, account, ttl).await?;
        }
        if let Some(file) = self.file()
            && !resources.touch(file, account, ttl).await?
        {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn preflight(&self) -> Option<&dyn McpPreflight> {
        match &self.guard {
            Guard::Video(_) => None,
            Guard::Sound { call, .. } => call.preflight(),
        }
    }

    pub(super) fn prohibits_replay(&self) -> bool {
        match &self.guard {
            Guard::Video(_) => false,
            Guard::Sound { call, .. } => call.generates_audio(),
        }
    }

    pub(super) async fn observe(
        &self,
        resources: &ResourceBindings,
        account: &ProviderAccount,
        key: &ClientApiKeyId,
        ttl: Duration,
        body: &[u8],
    ) -> Result<(), ProviderError> {
        match &self.guard {
            Guard::Video(_) => Ok(()),
            Guard::Sound { call, .. } => call.observe(resources, account, key, ttl, body).await,
        }
    }
}
