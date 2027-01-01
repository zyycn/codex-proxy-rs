//! 插件自有资源的管理入口与原子持久化端口

use super::store::AdminStoreResult;
use crate::model::{
    AdminError, MutationContext,
    account_groups::{CreateAccountGroup, NewAccountGroup},
    client_keys::NewClientKey,
    plugin_provider::{
        ChangeProviderGroups, DeleteProviderAccount, EndpointAccountBinding, ProviderAccount,
        ProviderCatalog, ProviderCredential, ProviderCredentialRequest, ProviderExecutionCheck,
        ProviderGroup, PublishProviderModels, SaveProviderAccount,
    },
    plugin_resources::{
        GroupMembersChange, GroupMembersChanged, ManagedKeyConfig, ManagedResource,
        PluginResourceOwner, ResourceMutation,
    },
};
use async_trait::async_trait;
use std::num::NonZeroU32;

#[async_trait]
pub trait PluginResourceAccess: Send + Sync {
    async fn list_provider_accounts(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderAccount>, AdminError>;

    async fn save_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: SaveProviderAccount,
        context: &MutationContext,
    ) -> Result<ProviderAccount, AdminError>;

    async fn delete_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: DeleteProviderAccount,
        context: &MutationContext,
    ) -> Result<(), AdminError>;

    async fn provider_credential(
        &self,
        owner: &PluginResourceOwner,
        request: ProviderCredentialRequest,
    ) -> Result<ProviderCredential, AdminError>;

    async fn list_provider_groups(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderGroup>, AdminError>;

    async fn change_provider_groups(
        &self,
        owner: &PluginResourceOwner,
        command: ChangeProviderGroups,
        context: &MutationContext,
    ) -> Result<ProviderAccount, AdminError>;

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> Result<(), AdminError>;

    /// 任务绑定仅定位原账号，执行时仍须通过当前授权
    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> Result<Option<EndpointAccountBinding>, AdminError>;

    /// 同实例和客户端 Key 下的任务只允许原账号重复确认
    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: u64,
    ) -> Result<(), AdminError>;

    /// 只解除查询时命中的那一条绑定，已消失或已被替换时不做修改
    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> Result<(), AdminError>;

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<ProviderCatalog, AdminError>;

    async fn publish_provider_models(
        &self,
        owner: &PluginResourceOwner,
        command: PublishProviderModels,
        context: &MutationContext,
    ) -> Result<ProviderCatalog, AdminError>;

    async fn ensure_group(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        command: CreateAccountGroup,
        context: &MutationContext,
    ) -> Result<ManagedResource, AdminError>;
    async fn ensure_key(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        groups: Vec<String>,
        command: ManagedKeyConfig,
        context: &MutationContext,
    ) -> Result<ManagedResource, AdminError>;
    async fn change_members(
        &self,
        owner: &PluginResourceOwner,
        command: GroupMembersChange,
        context: &MutationContext,
    ) -> Result<GroupMembersChanged, AdminError>;
}

#[async_trait]
pub trait PluginResourceStore: Send + Sync {
    async fn list_provider_accounts(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderAccount>>;

    async fn save_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: SaveProviderAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>>;

    async fn delete_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: DeleteProviderAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<()>>;

    async fn provider_credential(
        &self,
        owner: &PluginResourceOwner,
        request: ProviderCredentialRequest,
    ) -> AdminStoreResult<ProviderCredential>;

    async fn list_provider_groups(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderGroup>>;

    async fn change_provider_groups(
        &self,
        owner: &PluginResourceOwner,
        command: ChangeProviderGroups,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>>;

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> AdminStoreResult<()>;

    /// 任务绑定仅定位原账号，执行时仍须通过当前授权
    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> AdminStoreResult<Option<EndpointAccountBinding>>;

    /// 同实例和客户端 Key 下的任务只允许原账号重复确认
    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: NonZeroU32,
    ) -> AdminStoreResult<()>;

    /// 只解除查询时命中的那一条绑定，已消失或已被替换时不做修改
    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> AdminStoreResult<()>;

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<ProviderCatalog>;

    async fn publish_provider_models(
        &self,
        owner: &PluginResourceOwner,
        command: PublishProviderModels,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderCatalog>>;

    async fn ensure_group(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        command: NewAccountGroup,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ManagedResource>>;
    async fn ensure_key(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        groups: Vec<String>,
        command: NewClientKey,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ManagedResource>>;
    async fn change_members(
        &self,
        owner: &PluginResourceOwner,
        command: GroupMembersChange,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<GroupMembersChanged>>;
}
