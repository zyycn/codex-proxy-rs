//! 插件自有资源、平台授权与模型目录的校验及发布编排

use crate::{
    model::{
        AdminError, MutationContext,
        account_groups::{CreateAccountGroup, NewAccountGroup},
        accounts::valid_account_name,
        client_keys::{NewClientKey, validate_group_ids},
        plugin_provider::{
            ChangeProviderGroups, DeleteProviderAccount, EndpointAccountBinding, ProviderAccount,
            ProviderCatalog, ProviderCredential, ProviderCredentialRequest, ProviderExecutionCheck,
            ProviderGroup, PublishProviderModels, SaveProviderAccount, valid_authentication_kind,
            valid_provider_id,
        },
        plugin_resources::{
            GroupMembersChange, GroupMembersChanged, ManagedKeyConfig, ManagedResource,
            PluginResourceOwner, ResourceMutation, valid_resource_key,
        },
        problem::{AccountError, PluginError},
    },
    ports::plugin_resources::{PluginResourceAccess, PluginResourceStore},
};
use async_trait::async_trait;
use gateway_core::{
    account::ProviderAccountId,
    policy::ClientApiKeyId,
    routing::{AccountGroupId, UpstreamModelId},
    runtime::SnapshotControl,
};
use std::{collections::BTreeSet, num::NonZeroU32, sync::Arc};
use uuid::Uuid;

pub(crate) struct DefaultPluginResourceAccess {
    pub store: Arc<dyn PluginResourceStore>,
    pub snapshot: Arc<dyn SnapshotControl>,
}

impl DefaultPluginResourceAccess {
    async fn publish<T>(
        &self,
        result: crate::ports::store::AdminStoreResult<ResourceMutation<T>>,
    ) -> Result<T, AdminError> {
        let result = result.map_err(|error| super::map_store_error(error, "plugin resource"))?;
        if let Some(revision) = result.revision {
            super::publish_committed(self.snapshot.as_ref(), revision).await?;
        }
        Ok(result.value)
    }
}

#[async_trait]
impl PluginResourceAccess for DefaultPluginResourceAccess {
    async fn list_provider_accounts(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderAccount>, AdminError> {
        self.store
            .list_provider_accounts(owner)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider"))
    }

    async fn save_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: SaveProviderAccount,
        context: &MutationContext,
    ) -> Result<ProviderAccount, AdminError> {
        validate_account(&command)?;
        self.publish(
            self.store
                .save_provider_account(owner, command, context)
                .await,
        )
        .await
    }

    async fn delete_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: DeleteProviderAccount,
        context: &MutationContext,
    ) -> Result<(), AdminError> {
        validate_account_revision(&command.account_id, command.expected_revision)?;
        self.publish(
            self.store
                .delete_provider_account(owner, command, context)
                .await,
        )
        .await
    }

    async fn provider_credential(
        &self,
        owner: &PluginResourceOwner,
        request: ProviderCredentialRequest,
    ) -> Result<ProviderCredential, AdminError> {
        validate_account_revision(&request.account_id, request.credential_revision)?;
        self.store
            .provider_credential(owner, request)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider"))
    }

    async fn list_provider_groups(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderGroup>, AdminError> {
        self.store
            .list_provider_groups(owner)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider"))
    }

    async fn change_provider_groups(
        &self,
        owner: &PluginResourceOwner,
        command: ChangeProviderGroups,
        context: &MutationContext,
    ) -> Result<ProviderAccount, AdminError> {
        validate_account_revision(&command.account_id, command.expected_revision)?;
        let groups = command
            .group_ids
            .iter()
            .cloned()
            .map(AccountGroupId::new)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| PluginError::InvalidGroupId)?;
        validate_group_ids(&groups).map_err(|_| PluginError::InvalidGroupSelection)?;
        self.publish(
            self.store
                .change_provider_groups(owner, command, context)
                .await,
        )
        .await
    }

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> Result<(), AdminError> {
        if check.group_ids.is_empty()
            || !valid_provider_id(&check.provider_id)
            || check
                .model_id
                .as_deref()
                .is_some_and(|model| UpstreamModelId::new(model).is_err())
        {
            return Err(PluginError::ProviderAccessRequired.into());
        }
        self.store
            .authorize_provider_execution(owner, check)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider"))
    }

    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> Result<Option<EndpointAccountBinding>, AdminError> {
        validate_binding(key_id, task)?;
        self.store
            .endpoint_account(owner, key_id, task)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider task"))
    }

    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: u64,
    ) -> Result<(), AdminError> {
        validate_binding(key_id, task)?;
        ProviderAccountId::new(account_id).map_err(|_| AccountError::IdInvalid)?;
        let ttl_seconds = u32::try_from(ttl_seconds)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or(PluginError::InvalidTaskExpiry)?;
        self.store
            .bind_endpoint_account(owner, key_id, task, account_id, ttl_seconds)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider task"))
    }

    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> Result<(), AdminError> {
        validate_binding(key_id, task)?;
        ProviderAccountId::new(&binding.account_id).map_err(|_| AccountError::IdInvalid)?;
        self.store
            .release_endpoint_account(owner, key_id, task, binding)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider task"))
    }

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<ProviderCatalog, AdminError> {
        self.store
            .provider_models(owner)
            .await
            .map_err(|error| super::map_store_error(error, "plugin provider"))
    }

    async fn publish_provider_models(
        &self,
        owner: &PluginResourceOwner,
        command: PublishProviderModels,
        context: &MutationContext,
    ) -> Result<ProviderCatalog, AdminError> {
        validate_models(&command)?;
        self.publish(
            self.store
                .publish_provider_models(owner, command, context)
                .await,
        )
        .await
    }

    async fn ensure_group(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        command: CreateAccountGroup,
        context: &MutationContext,
    ) -> Result<ManagedResource, AdminError> {
        let id = AccountGroupId::new(format!("grp_{}", Uuid::now_v7().simple()))
            .map_err(|_| AdminError::internal("创建账号组 ID 失败"))?;
        self.publish(
            self.store
                .ensure_group(
                    owner,
                    resource_key,
                    NewAccountGroup {
                        permissions: command.permissions,
                        model_access: command.model_access,
                        id,
                        name: command.name,
                        description: command.description,
                        color: command.color,
                        fast_mode: command.fast_mode,
                    },
                    context,
                )
                .await,
        )
        .await
    }

    async fn ensure_key(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        groups: Vec<String>,
        command: ManagedKeyConfig,
        context: &MutationContext,
    ) -> Result<ManagedResource, AdminError> {
        let id = ClientApiKeyId::new(format!("key_{}", Uuid::now_v7().simple()))
            .map_err(|_| AdminError::internal("创建 Key ID 失败"))?;
        self.publish(
            self.store
                .ensure_key(
                    owner,
                    resource_key,
                    groups,
                    NewClientKey {
                        validity: Default::default(),
                        peer_sharing: Default::default(),
                        id,
                        name: command.name,
                        label: None,
                        group_ids: Vec::new(),
                        limits: command.limits,
                        budget: command.budget,
                        request_profile_overrides: Default::default(),
                        plaintext: super::client_keys::generate_key(),
                    },
                    context,
                )
                .await,
        )
        .await
    }

    async fn change_members(
        &self,
        owner: &PluginResourceOwner,
        command: GroupMembersChange,
        context: &MutationContext,
    ) -> Result<GroupMembersChanged, AdminError> {
        self.publish(self.store.change_members(owner, command, context).await)
            .await
    }
}

fn validate_binding(key_id: &str, task: &str) -> Result<(), AdminError> {
    ClientApiKeyId::new(key_id).map_err(|_| PluginError::InvalidClientKeyId)?;
    if task.trim().is_empty() || task.chars().any(char::is_control) {
        return Err(PluginError::InvalidTaskId.into());
    }
    Ok(())
}

fn validate_account_revision(account_id: &str, revision: u64) -> Result<(), AdminError> {
    ProviderAccountId::new(account_id).map_err(|_| AccountError::IdInvalid)?;
    if revision == 0 {
        return Err(PluginError::InvalidAccountRevision.into());
    }
    Ok(())
}

fn validate_account(command: &SaveProviderAccount) -> Result<(), AdminError> {
    if !valid_resource_key(&command.resource_key) {
        return Err(PluginError::InvalidAccountResourceKey.into());
    }
    if command.name.trim().is_empty() || !valid_account_name(&command.name) {
        return Err(PluginError::InvalidAccountName.into());
    }
    if !valid_authentication_kind(&command.authentication_kind) {
        return Err(PluginError::InvalidAccountAuth.into());
    }
    if command.expected_revision == Some(0) {
        return Err(PluginError::InvalidAccountRevision.into());
    }
    if command.expected_revision.is_none() && command.credential.is_none() {
        return Err(PluginError::AccountCredentialsRequired.into());
    }
    if let Some(id) = &command.proxy_id {
        super::proxies::validate_proxy_id(id)?;
    }
    for time in [command.expires_at_ms, command.unavailable_until_ms]
        .into_iter()
        .flatten()
    {
        if chrono::DateTime::from_timestamp_millis(time).is_none() {
            return Err(PluginError::AccountTimeOutOfRange.into());
        }
    }
    Ok(())
}

fn validate_models(command: &PublishProviderModels) -> Result<(), AdminError> {
    let mut ids = BTreeSet::new();
    for model in &command.models {
        if !ids.insert(&model.id) {
            return Err(PluginError::DuplicateModelId.into());
        }
        let mut accounts = BTreeSet::new();
        for account in &model.account_ids {
            if ProviderAccountId::new(account).is_err() || !accounts.insert(account) {
                return Err(PluginError::InvalidModelAccounts.into());
            }
        }
    }
    Ok(())
}
