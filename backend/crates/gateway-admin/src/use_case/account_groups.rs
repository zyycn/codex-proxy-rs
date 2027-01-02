//! 账号分组的查询、配置与运行态容量聚合用例

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::SystemTime,
};

use async_trait::async_trait;
use gateway_core::{
    account::{AccountStatus, resolve_account_status},
    routing::{AccountGroupId, UpstreamModelId},
    runtime::{RuntimeSnapshotHandle, SnapshotControl},
};
use uuid::Uuid;

use crate::{
    model::{
        AdminError, BatchResult, MutationContext, Revision,
        account_groups::{
            AccountGroupAccountSummary, AccountGroupCapacity, AccountGroupListQuery,
            AccountGroupMemberFact, AccountGroupMutation, AccountGroupOptionsPage,
            AccountGroupPage, AccountGroupRecord, CreateAccountGroup, DeleteAccountGroup,
            NewAccountGroup, SetAccountGroupEnabled, UpdateAccountGroup,
        },
        problem::GroupError,
    },
    ports::store::{
        AccountGroupStore, AccountRuntimeStore, AdminStoreError, AdminStoreErrorKind,
        CLIENT_KEY_REFERENCE, PLUGIN_ACCOUNT_REFERENCE, PLUGIN_OWNERSHIP,
    },
};

use super::{map_store_error, publish_committed};

/// 面向 API 的账号分组管理服务
#[async_trait]
pub trait AccountGroupService: Send + Sync {
    fn models(&self, group: &AccountGroupId) -> Result<Vec<UpstreamModelId>, AdminError>;
    async fn list(&self, query: AccountGroupListQuery) -> Result<AccountGroupPage, AdminError>;
    async fn list_options(
        &self,
        query: AccountGroupListQuery,
    ) -> Result<AccountGroupOptionsPage, AdminError>;
    async fn create(
        &self,
        context: &MutationContext,
        command: CreateAccountGroup,
    ) -> Result<AccountGroupMutation, AdminError>;
    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccountGroup,
    ) -> Result<AccountGroupMutation, AdminError>;
    async fn set_enabled(
        &self,
        context: &MutationContext,
        command: SetAccountGroupEnabled,
    ) -> Result<AccountGroupMutation, AdminError>;
    async fn delete_batch(
        &self,
        context: &MutationContext,
        commands: Vec<DeleteAccountGroup>,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError>;
}

pub(crate) struct DefaultAccountGroupService {
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    store: Arc<dyn AccountGroupStore>,
    runtime: Arc<dyn AccountRuntimeStore>,
    snapshot: Arc<dyn SnapshotControl>,
    published_snapshot: RuntimeSnapshotHandle,
}

impl DefaultAccountGroupService {
    #[must_use]
    pub(crate) fn new(
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
        store: Arc<dyn AccountGroupStore>,
        runtime: Arc<dyn AccountRuntimeStore>,
        snapshot: Arc<dyn SnapshotControl>,
        published_snapshot: RuntimeSnapshotHandle,
    ) -> Self {
        Self {
            upstream_info,
            store,
            runtime,
            snapshot,
            published_snapshot,
        }
    }

    async fn enrich_records(&self, records: &mut [AccountGroupRecord]) -> Result<(), AdminError> {
        if records.is_empty() {
            return Ok(());
        }
        let group_ids = records
            .iter()
            .map(|record| record.id.clone())
            .collect::<Vec<_>>();
        let members = self
            .store
            .load_account_group_members(&group_ids)
            .await
            .map_err(|error| map_store_error(error, "account group members"))?;
        let account_ids = members
            .iter()
            .map(|member| member.account_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let runtime = match self.runtime.account_runtime(&account_ids).await {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::warn!(error = %error, "account group runtime projection is unavailable");
                Default::default()
            }
        };
        project_group_runtime(records, &members, &runtime, self.upstream_info.as_deref());
        Ok(())
    }

    async fn publish(
        &self,
        result: Result<AccountGroupMutation, crate::ports::store::AdminStoreError>,
    ) -> Result<AccountGroupMutation, AdminError> {
        let mut result = result.map_err(|error| map_store_error(error, "account group"))?;
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        if let Some(record) = result.record.as_mut()
            && let Err(error) = self.enrich_records(std::slice::from_mut(record)).await
        {
            tracing::warn!(group_id = %result.id.as_str(), error = %error, "committed account group runtime projection is unavailable");
            // record 可缺省；不要用未完成的容量投影冒充有效展示数据。
            result.record = None;
        }
        Ok(result)
    }
}

#[async_trait]
impl AccountGroupService for DefaultAccountGroupService {
    fn models(&self, group: &AccountGroupId) -> Result<Vec<UpstreamModelId>, AdminError> {
        let snapshot = self
            .published_snapshot
            .acquire()
            .map_err(|_| GroupError::CatalogUnavailable)?;
        Ok(snapshot.upstream_models_for_group(group))
    }

    async fn list(&self, query: AccountGroupListQuery) -> Result<AccountGroupPage, AdminError> {
        let mut page = self
            .store
            .list_account_groups(query)
            .await
            .map_err(|error| map_store_error(error, "account group"))?;
        self.enrich_records(&mut page.items).await?;
        Ok(page)
    }

    async fn list_options(
        &self,
        query: AccountGroupListQuery,
    ) -> Result<AccountGroupOptionsPage, AdminError> {
        self.store
            .list_account_group_options(query)
            .await
            .map_err(|error| map_store_error(error, "account group options"))
    }

    async fn create(
        &self,
        context: &MutationContext,
        command: CreateAccountGroup,
    ) -> Result<AccountGroupMutation, AdminError> {
        crate::model::account_groups::validate_group_fields(
            &command.name,
            command.description.as_deref(),
        )?;
        let id = AccountGroupId::new(format!("grp_{}", Uuid::now_v7().simple()))
            .map_err(|_| AdminError::internal("创建账号组 ID 失败"))?;
        self.publish(
            self.store
                .create_account_group(
                    NewAccountGroup {
                        permissions: command.permissions,
                        model_access: command.model_access,
                        id,
                        name: command.name,
                        description: command.description,
                        fast_mode: command.fast_mode,
                        color: command.color,
                    },
                    context,
                )
                .await,
        )
        .await
    }

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccountGroup,
    ) -> Result<AccountGroupMutation, AdminError> {
        crate::model::account_groups::validate_group_fields(
            &command.name,
            command.description.as_deref(),
        )?;
        self.publish(self.store.update_account_group(command, context).await)
            .await
    }

    async fn set_enabled(
        &self,
        context: &MutationContext,
        command: SetAccountGroupEnabled,
    ) -> Result<AccountGroupMutation, AdminError> {
        self.publish(self.store.set_account_group_enabled(command, context).await)
            .await
    }

    async fn delete_batch(
        &self,
        context: &MutationContext,
        commands: Vec<DeleteAccountGroup>,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError> {
        super::validate_delete_ids(commands.iter().map(|command| command.id.as_str()))?;
        let results = self
            .store
            .delete_account_groups(commands, context)
            .await
            .map_err(|error| map_store_error(error, "account group"))?;
        super::publish_deletions(self.snapshot.as_ref(), results, map_delete_error).await
    }
}

fn project_group_runtime(
    records: &mut [AccountGroupRecord],
    members: &[AccountGroupMemberFact],
    runtime: &crate::model::accounts::AccountRuntimeSnapshot,
    upstream: Option<&dyn crate::ports::peer::PeerUpstreamService>,
) {
    let now = SystemTime::now();
    let mut status_by_account = BTreeMap::new();
    let mut slots_by_account = BTreeMap::new();
    let mut accounts_by_group = BTreeMap::<&str, Vec<&str>>::new();
    for member in members {
        let mut status = member.status.clone();
        status.cooldown = runtime.cooldown.get(&member.account_id).copied();
        status_by_account
            .entry(member.account_id.as_str())
            .or_insert_with(|| resolve_account_status(&status, now).status);
        slots_by_account
            .entry(member.account_id.as_str())
            .or_insert_with(|| {
                member
                    .inherited_version
                    .as_ref()
                    .and_then(|version| upstream?.observed_concurrency_limit(version, now))
                    .map(|limit| u64::from(limit.get()))
                    .or(member.total_slots)
            });
        accounts_by_group
            .entry(member.group_id.as_str())
            .or_default()
            .push(member.account_id.as_str());
    }
    for record in records {
        let account_ids = accounts_by_group
            .get(record.id.as_str())
            .map_or(&[][..], Vec::as_slice);
        let available_ids = account_ids
            .iter()
            .copied()
            .filter(|account_id| status_by_account.get(account_id) == Some(&AccountStatus::Normal))
            .collect::<Vec<_>>();
        let total = u64::try_from(account_ids.len()).unwrap_or(u64::MAX);
        let available = u64::try_from(available_ids.len()).unwrap_or(u64::MAX);
        record.account_summary = AccountGroupAccountSummary {
            available,
            limited: total.saturating_sub(available),
            total,
        };
        record.capacity = AccountGroupCapacity {
            used_slots: if available_ids.is_empty() {
                Some(0)
            } else {
                runtime.in_flight.as_ref().map(|in_flight| {
                    available_ids.iter().fold(0_u64, |sum, account_id| {
                        sum.saturating_add(in_flight.get(*account_id).copied().unwrap_or(0))
                    })
                })
            },
            total_slots: available_ids.iter().try_fold(0_u64, |sum, account_id| {
                Some(sum.saturating_add(slots_by_account.get(*account_id).copied().flatten()?))
            }),
        };
    }
}

fn map_delete_error(error: AdminStoreError) -> AdminError {
    if error.kind() != AdminStoreErrorKind::Conflict {
        return map_store_error(error, "account group");
    }
    let problem = match error.resource() {
        PLUGIN_OWNERSHIP => GroupError::PluginManaged,
        CLIENT_KEY_REFERENCE => GroupError::KeyReference,
        PLUGIN_ACCOUNT_REFERENCE => GroupError::PluginAccountReference,
        _ => GroupError::InUse,
    };
    AdminError::from(problem).with_source(error)
}
