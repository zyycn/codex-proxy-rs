//! 插件队列观测、分组容量与资源写入

use super::account_groups::{AccountGroupService, DefaultAccountGroupService};
use crate::{
    model::{
        AdminError, MutationContext,
        account_groups::{
            AccountGroupListQuery, AccountGroupPage, CreateAccountGroup, NewAccountGroup,
        },
        client_keys::NewClientKey,
        plugin_resources::{
            AccountQueue, AccountQueuePage, AccountSchedulingUpdate, GroupMembersChange,
            GroupMembersChanged, KeyQueues, ManagedKeyConfig, ManagedResource, PluginResourceOwner,
            ResourceMutation,
        },
        provider_credentials::PluginAccountListQuery,
    },
    ports::{
        peer::PeerUpstreamService,
        plugin_resources::{PluginResourceAccess, PluginResourceStore, QueueStore},
        provider::{AccountFactsChange, ProviderAdminRegistry},
        store::{AccountRuntimeStore, AccountStore},
    },
};
use async_trait::async_trait;
use gateway_core::{
    account::{CredentialRevision, ProviderAccountId, QuotaObservationVersion},
    policy::ClientApiKeyId,
    provider_ports::ProviderConcurrencyPool,
    routing::AccountGroupId,
    runtime::{RuntimeSnapshotHandle, SnapshotControl},
};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) struct DefaultPluginResourceAccess {
    pub providers: ProviderAdminRegistry,
    pub accounts: Arc<dyn AccountStore>,
    pub runtime: Arc<dyn AccountRuntimeStore>,
    pub queues: Arc<dyn QueueStore>,
    pub published: RuntimeSnapshotHandle,
    pub groups: DefaultAccountGroupService,
    pub upstream_info: Option<Arc<dyn PeerUpstreamService>>,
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
    async fn update_account_scheduling(
        &self,
        owner: &PluginResourceOwner,
        mut command: AccountSchedulingUpdate,
        context: &MutationContext,
    ) -> Result<bool, AdminError> {
        if command.expected.name != command.replacement.name {
            command.replacement.name = command.replacement.name.trim().to_owned();
            if !crate::model::accounts::valid_account_name(&command.replacement.name) {
                return Err(AdminError::invalid(
                    "账号名称最多 512 字节，不能包含控制字符",
                ));
            }
        }
        let id = command.account_id.clone();
        let ids = std::slice::from_ref(&id);
        let scopes = self
            .accounts
            .credential_export_scopes(ids)
            .await
            .map_err(|e| super::map_store_error(e, "provider accounts"))?;
        let scope = scopes
            .get(id.as_str())
            .ok_or_else(|| AdminError::not_found("服务商账号不存在"))?;
        let provider = self
            .providers
            .require(&scope.provider_kind)
            .map_err(|e| super::map_provider_error(e, "provider account"))?;
        let disabling = command.expected.enabled && !command.replacement.enabled;
        let result = self
            .store
            .update_account_scheduling(owner, command, context)
            .await
            .map_err(|e| super::map_store_error(e, "provider account"))?;
        if let Some(revision) = result.revision {
            if disabling {
                super::notify_account_unavailable(
                    self.upstream_info.as_deref(),
                    provider.as_ref(),
                    &id,
                )
                .await;
            }
            super::notify_account_facts_changed(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                AccountFactsChange::updated(ids),
            )
            .await;
            super::publish_committed(self.snapshot.as_ref(), revision).await?;
        }
        Ok(result.value)
    }

    async fn account_queues(
        &self,
        query: PluginAccountListQuery,
    ) -> Result<AccountQueuePage, AdminError> {
        let policy = self
            .published
            .acquire()
            .map_err(|_| AdminError::unavailable("调度快照尚未就绪"))?
            .account_selection_policy();
        let page = self
            .accounts
            .list_plugin_accounts(query)
            .await
            .map_err(|e| super::map_store_error(e, "account"))?;
        let names: Vec<_> = page.accounts.iter().map(|a| a.id.clone()).collect();
        let ids = names
            .iter()
            .cloned()
            .map(ProviderAccountId::new)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| AdminError::internal("账号 ID 无效"))?;
        let (ordinary, reserved, runtime) = tokio::join!(
            self.queues.accounts(&ids, ProviderConcurrencyPool::Shared),
            self.queues
                .accounts(&ids, ProviderConcurrencyPool::Reserved),
            self.runtime.account_rate_limits(&names),
        );
        let now = std::time::SystemTime::now();
        let accounts = page
            .accounts
            .into_iter()
            .zip(ids)
            .enumerate()
            .map(|(index, (account, id))| {
                let maximum_concurrency = account
                    .concurrency_limit
                    .or_else(|| {
                        self.upstream_info.as_ref()?.observed_concurrency_limit(
                            &QuotaObservationVersion {
                                account_id: id,
                                credential_revision: CredentialRevision::new(
                                    account.credential_revision.get(),
                                )
                                .ok()?,
                                observed_at: account.quota.observed_at()?,
                            },
                            now,
                        )
                    })
                    .map_or(policy.max_concurrent_per_account().get(), |v| v.get());
                AccountQueue {
                    available: runtime
                        .as_ref()
                        .ok()
                        .map(|r| account.display_status(r, now).available),
                    maximum_concurrency,
                    account,
                    ordinary: ordinary.get(index).copied().unwrap_or_default(),
                    reserved: reserved.get(index).copied().unwrap_or_default(),
                }
            })
            .collect();
        Ok(AccountQueuePage {
            accounts,
            next_cursor: page.next_cursor,
            max_waiting: policy.queue_policy().max_waiting,
            guardian_reserved_concurrency: policy.openai_guardian_reserved_concurrency(),
        })
    }

    async fn key_queues(&self, ids: &[ClientApiKeyId]) -> Result<KeyQueues, AdminError> {
        if !(1..=usize::from(crate::model::PageSize::MAX)).contains(&ids.len()) {
            return Err(AdminError::invalid("每次请查询 1 至 200 个 Key"));
        }
        let max_waiting = self
            .published
            .acquire()
            .map_err(|_| AdminError::unavailable("调度快照尚未就绪"))?
            .client_queue_policy()
            .max_waiting;
        Ok(KeyQueues {
            max_waiting,
            counts: self.queues.keys(ids).await,
        })
    }

    async fn groups(&self, query: AccountGroupListQuery) -> Result<AccountGroupPage, AdminError> {
        self.groups.list(query).await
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
