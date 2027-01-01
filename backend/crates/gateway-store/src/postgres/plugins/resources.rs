//! 插件资源写入在同一事务中验证当前实例、访问域与资源归属

use super::super::{
    account_groups::insert_account_group_in_transaction,
    append_admin_audit_event_in_transaction, bump_config_revision_in_transaction,
    client_keys::{NewClientApiKey, insert_client_api_key_in_transaction},
};
use super::{PgPluginStore, provider};
use crate::{admin_revision, admin_store_error, mutation_audit};
use async_trait::async_trait;
use gateway_admin::model::audit::MutationAuditOperation;
use gateway_admin::{
    model::{
        MutationContext,
        account_groups::NewAccountGroup,
        client_keys::NewClientKey,
        plugin_provider::{
            ChangeProviderGroups, DeleteProviderAccount, EndpointAccountBinding, ProviderAccount,
            ProviderCatalog, ProviderCredential, ProviderCredentialRequest, ProviderExecutionCheck,
            ProviderGroup, PublishProviderModels, SaveProviderAccount,
        },
        plugin_resources::{
            GroupMembersChange, GroupMembersChanged, ManagedResource, PluginResourceOwner,
            ResourceMutation, valid_resource_key,
        },
    },
    ports::{
        plugin_resources::PluginResourceStore,
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
    },
};
use sqlx::{Postgres, Row as _, Transaction};
use std::{collections::BTreeSet, num::NonZeroU32};

fn unavailable() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        "plugin resource",
        "plugin resource store is unavailable",
    )
}

fn denied() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Conflict,
        "plugin resource",
        "plugin instance or resource authorization changed",
    )
}
fn invalid() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Invalid,
        "plugin resource",
        "invalid plugin resource input",
    )
}

fn validate_resource_key(key: &str) -> AdminStoreResult<()> {
    if !valid_resource_key(key) {
        return Err(invalid());
    }
    Ok(())
}

async fn finish<T>(
    mut tx: Transaction<'_, Postgres>,
    context: &MutationContext,
    kind: MutationAuditOperation,
    id: &str,
    changed: bool,
    value: T,
) -> AdminStoreResult<ResourceMutation<T>> {
    let revision = if changed {
        let revision = bump_config_revision_in_transaction(&mut tx)
            .await
            .map_err(|e| admin_store_error("plugin resource", e))?;
        let audit = mutation_audit(context, kind, id, vec!["plugin_owned_resource".to_owned()]);
        append_admin_audit_event_in_transaction(&mut tx, audit, revision)
            .await
            .map_err(|e| admin_store_error("plugin resource", e))?;
        Some(admin_revision(revision)?)
    } else {
        None
    };
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(ResourceMutation { revision, value })
}

fn resource(row: &sqlx::postgres::PgRow) -> AdminStoreResult<ManagedResource> {
    Ok(ManagedResource {
        id: row.try_get("id").map_err(|_| unavailable())?,
        name: row.try_get("name").map_err(|_| unavailable())?,
        enabled: row.try_get("enabled").map_err(|_| unavailable())?,
    })
}

#[async_trait]
impl PluginResourceStore for PgPluginStore {
    async fn list_provider_accounts(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderAccount>> {
        provider::list_accounts(&self.pool, owner).await
    }

    async fn save_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: SaveProviderAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>> {
        validate_resource_key(&command.resource_key)?;
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let (account, changed) = provider::save(&mut tx, owner, command).await?;
        let id = account.account_id.clone();
        finish(
            tx,
            context,
            MutationAuditOperation::ProviderAccountUpdate,
            &id,
            changed,
            account,
        )
        .await
    }

    async fn delete_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: DeleteProviderAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<()>> {
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        provider::delete(&mut tx, owner, &command).await?;
        finish(
            tx,
            context,
            MutationAuditOperation::ProviderAccountDelete,
            &command.account_id,
            true,
            (),
        )
        .await
    }

    async fn provider_credential(
        &self,
        owner: &PluginResourceOwner,
        request: ProviderCredentialRequest,
    ) -> AdminStoreResult<ProviderCredential> {
        provider::read_credential(&self.pool, owner, request).await
    }

    async fn list_provider_groups(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderGroup>> {
        provider::list_groups(&self.pool, owner).await
    }

    async fn change_provider_groups(
        &self,
        owner: &PluginResourceOwner,
        command: ChangeProviderGroups,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>> {
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let (account, changed) = provider::change_groups(&mut tx, owner, &command).await?;
        finish(
            tx,
            context,
            MutationAuditOperation::PluginProviderAccountAuthorize,
            &command.account_id,
            changed,
            account,
        )
        .await
    }

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> AdminStoreResult<()> {
        provider::authorize(&self.pool, owner, check).await
    }

    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> AdminStoreResult<Option<EndpointAccountBinding>> {
        provider::endpoint_account(&self.pool, owner, key_id, task).await
    }

    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: NonZeroU32,
    ) -> AdminStoreResult<()> {
        provider::bind_endpoint_account(&self.pool, owner, key_id, task, account_id, ttl_seconds)
            .await
    }

    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> AdminStoreResult<()> {
        provider::release_endpoint_account(&self.pool, owner, key_id, task, binding).await
    }

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<ProviderCatalog> {
        provider::catalog(&self.pool, owner).await
    }

    async fn publish_provider_models(
        &self,
        owner: &PluginResourceOwner,
        command: PublishProviderModels,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderCatalog>> {
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let (catalog, changed) = provider::publish(&mut tx, owner, command).await?;
        finish(
            tx,
            context,
            MutationAuditOperation::PluginProviderCatalogPublish,
            &owner.instance_id,
            changed,
            catalog,
        )
        .await
    }

    async fn ensure_group(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        command: NewAccountGroup,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ManagedResource>> {
        validate_resource_key(&resource_key)?;
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let instance = uuid::Uuid::parse_str(&owner.instance_id).map_err(|_| denied())?;
        if let Some(row) = sqlx::query(
            "select g.id,g.name,g.enabled from plugin_account_group_resources r
             join account_groups g on g.id=r.group_id
             where r.instance_id=$1 and r.resource_key=$2",
        )
        .bind(instance)
        .bind(&resource_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        {
            return finish(
                tx,
                context,
                MutationAuditOperation::AccountGroupPluginReconcile,
                "",
                false,
                resource(&row)?,
            )
            .await;
        }
        insert_account_group_in_transaction(&mut tx, &command)
            .await
            .map_err(|e| admin_store_error("account group", e))?;
        sqlx::query("insert into plugin_account_group_resources(instance_id,resource_key,group_id) values($1,$2,$3)")
            .bind(instance)
            .bind(resource_key)
            .bind(command.id.as_str())
            .execute(&mut *tx)
            .await.map_err(|_| unavailable())?;
        let value = ManagedResource {
            id: command.id.as_str().to_owned(),
            name: command.name,
            enabled: true,
        };
        finish(
            tx,
            context,
            MutationAuditOperation::AccountGroupPluginReconcile,
            command.id.as_str(),
            true,
            value,
        )
        .await
    }

    async fn ensure_key(
        &self,
        owner: &PluginResourceOwner,
        resource_key: String,
        groups: Vec<String>,
        command: NewClientKey,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ManagedResource>> {
        validate_resource_key(&resource_key)?;
        if groups.is_empty()
            || groups.len() > 64
            || groups.iter().collect::<BTreeSet<_>>().len() != groups.len()
        {
            return Err(invalid());
        }
        for group in &groups {
            validate_resource_key(group)?;
        }
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let instance = uuid::Uuid::parse_str(&owner.instance_id).map_err(|_| denied())?;
        if let Some(row) = sqlx::query(
            "select k.id,k.name,k.enabled from plugin_client_api_key_resources r
             join client_api_keys k on k.id=r.key_id
             where r.instance_id=$1 and r.resource_key=$2",
        )
        .bind(instance)
        .bind(&resource_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        {
            return finish(
                tx,
                context,
                MutationAuditOperation::ClientApiKeyPluginReconcile,
                "",
                false,
                resource(&row)?,
            )
            .await;
        }
        let group_ids: Vec<String> = sqlx::query_scalar("select group_id from plugin_account_group_resources where instance_id=$1 and resource_key=any($2::text[])")
            .bind(instance)
            .bind(&groups)
            .fetch_all(&mut *tx)
            .await.map_err(|_| unavailable())?;
        if group_ids.len() != groups.len() {
            return Err(denied());
        }
        let key = NewClientApiKey {
            validity: Default::default(),
            peer_sharing: Default::default(),
            request_profile_overrides: command.request_profile_overrides,
            id: command.id.as_str().to_owned(),
            name: command.name,
            label: command.label,
            key: command.plaintext,
            group_ids,
            budget: command.budget,
            max_concurrency: command.limits.max_concurrency,
            requests_per_minute: command.limits.requests_per_minute,
        };
        insert_client_api_key_in_transaction(&mut tx, &key)
            .await
            .map_err(|e| admin_store_error("client API key", e))?;
        sqlx::query(
            "insert into plugin_client_api_key_resources(instance_id,resource_key,key_id) values($1,$2,$3)",
        )
        .bind(instance)
        .bind(resource_key)
        .bind(&key.id)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
        let value = ManagedResource {
            id: key.id.clone(),
            name: key.name.trim().to_owned(),
            enabled: true,
        };
        finish(
            tx,
            context,
            MutationAuditOperation::ClientApiKeyPluginReconcile,
            &key.id,
            true,
            value,
        )
        .await
    }

    async fn change_members(
        &self,
        owner: &PluginResourceOwner,
        command: GroupMembersChange,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<GroupMembersChanged>> {
        validate_resource_key(&command.resource_key)?;
        let add: BTreeSet<_> = command.add.iter().collect();
        let remove: BTreeSet<_> = command.remove.iter().collect();
        if command.add.len() + command.remove.len() > 200
            || !add.is_disjoint(&remove)
            || add.len() != command.add.len()
            || remove.len() != command.remove.len()
        {
            return Err(invalid());
        }
        let mut tx = super::begin_plugin_mutation(&self.pool, owner).await?;
        let instance = uuid::Uuid::parse_str(&owner.instance_id).map_err(|_| denied())?;
        let group: String = sqlx::query_scalar(
            "select group_id from plugin_account_group_resources where instance_id=$1 and resource_key=$2
             and not exists(select 1 from provider_accounts where plugin_instance_id is not null
                            and (id=any($3::text[]) or id=any($4::text[])))",
        )
        .bind(instance)
        .bind(command.resource_key)
        .bind(&command.add)
        .bind(&command.remove)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(denied)?;
        // 已删除账号自然不再需要加入；外键负责与并发账号删除保持一致
        let added = sqlx::query(
            "insert into account_group_accounts(account_group_id,provider_account_id,created_at)
             select $1,id,now() from builtin_provider_accounts where id=any($2::text[])
             on conflict do nothing",
        )
        .bind(&group)
        .bind(command.add)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        .rows_affected();
        let removed = sqlx::query(
            "delete from account_group_accounts
             where account_group_id=$1 and provider_account_id=any($2::text[])",
        )
        .bind(&group)
        .bind(command.remove)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        .rows_affected();
        finish(
            tx,
            context,
            MutationAuditOperation::AccountGroupPluginReconcile,
            &group,
            added + removed > 0,
            GroupMembersChanged { added, removed },
        )
        .await
    }
}
