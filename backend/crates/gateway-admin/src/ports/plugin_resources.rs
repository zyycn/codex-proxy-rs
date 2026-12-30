//! 插件队列观测与资源管理端口

use super::store::AdminStoreResult;
use crate::model::{
    AdminError, MutationContext,
    account_groups::{
        AccountGroupListQuery, AccountGroupPage, CreateAccountGroup, NewAccountGroup,
    },
    client_keys::NewClientKey,
    plugin_resources::{
        AccountQueuePage, AccountSchedulingUpdate, GroupMembersChange, GroupMembersChanged,
        KeyQueues, ManagedKeyConfig, ManagedResource, PluginResourceOwner, QueueCounts,
        ResourceMutation,
    },
    provider_credentials::PluginAccountListQuery,
};
use async_trait::async_trait;
use gateway_core::{
    account::ProviderAccountId, policy::ClientApiKeyId, provider_ports::ProviderConcurrencyPool,
};

/// 只读已装配的队列与租约，按输入顺序返回
#[async_trait]
pub trait QueueStore: Send + Sync {
    async fn accounts(
        &self,
        ids: &[ProviderAccountId],
        pool: ProviderConcurrencyPool,
    ) -> Vec<QueueCounts>;
    async fn keys(&self, ids: &[ClientApiKeyId]) -> Vec<QueueCounts>;
}

#[async_trait]
pub trait PluginResourceAccess: Send + Sync {
    async fn update_account_scheduling(
        &self,
        owner: &PluginResourceOwner,
        command: AccountSchedulingUpdate,
        context: &MutationContext,
    ) -> Result<bool, AdminError>;

    async fn account_queues(
        &self,
        query: PluginAccountListQuery,
    ) -> Result<AccountQueuePage, AdminError>;
    async fn key_queues(&self, ids: &[ClientApiKeyId]) -> Result<KeyQueues, AdminError>;
    async fn groups(&self, query: AccountGroupListQuery) -> Result<AccountGroupPage, AdminError>;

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
    async fn update_account_scheduling(
        &self,
        owner: &PluginResourceOwner,
        command: AccountSchedulingUpdate,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<bool>>;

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
