//! Client API Key 管理用例

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gateway_core::{
    account::OpaqueProviderData, engine::budget::ClientBudgetStatus, policy::ClientApiKeyId,
    routing::ProviderKind, runtime::SnapshotControl,
};
use rand_core::{OsRng, RngCore as _};
use uuid::Uuid;

use crate::{
    model::{
        AdminError, BatchResult, MutationContext, Revision,
        client_keys::{
            BatchUpdateClientKeys, BudgetReferenceAccountPage, ClientKeyBudgetMutationOrigin,
            ClientKeyBudgetWindow, ClientKeyBudgetWindowPeriod, ClientKeyCursor,
            ClientKeyListQuery, ClientKeyMutation, ClientKeyOptionsPage, ClientKeyOptionsQuery,
            ClientKeyPage, ClientKeyRecord, ClientKeySecret, ClientKeySort, CreateClientKey,
            CreatedClientKey, DeleteClientKey, NewClientKey, ResetClientKeyBudget,
            SetClientKeyBudgetWindow, SetClientKeyEnabled, UpdateClientKey,
            UpdateClientKeyBudgetLimits,
        },
        problem::KeyError,
        settings::validate_request_profiles,
    },
    ports::store::{
        AdminStoreError, AdminStoreErrorKind, BatchClientKeyProfileMerger, ClientKeyStore,
        PLUGIN_OWNERSHIP, PLUGIN_TASK_BINDING,
    },
};

use super::{map_store_error, publish_committed};

/// API 消费的 Client Key 管理服务
#[async_trait]
pub trait ClientKeyService: Send + Sync {
    async fn budget_reference_accounts(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
        search: &str,
        after: &str,
    ) -> Result<BudgetReferenceAccountPage, AdminError>;

    async fn budget_window(
        &self,
        id: &ClientApiKeyId,
        period: ClientKeyBudgetWindowPeriod,
    ) -> Result<ClientKeyBudgetWindow, AdminError>;
    async fn set_budget_window(
        &self,
        context: &MutationContext,
        command: SetClientKeyBudgetWindow,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<u64, AdminError>;

    async fn get(&self, id: &ClientApiKeyId) -> Result<ClientKeyRecord, AdminError>;
    async fn list(&self, query: ClientKeyListQuery) -> Result<ClientKeyPage, AdminError>;
    async fn list_options(
        &self,
        query: ClientKeyOptionsQuery,
    ) -> Result<ClientKeyOptionsPage, AdminError>;
    async fn reveal(&self, id: &ClientApiKeyId) -> Result<ClientKeySecret, AdminError>;
    async fn create(
        &self,
        context: &MutationContext,
        command: CreateClientKey,
    ) -> Result<CreatedClientKey, AdminError>;
    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateClientKey,
    ) -> Result<ClientKeyMutation, AdminError>;
    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateClientKeys,
    ) -> Result<crate::model::Revision, AdminError>;
    async fn set_enabled(
        &self,
        context: &MutationContext,
        command: SetClientKeyEnabled,
    ) -> Result<ClientKeyMutation, AdminError>;
    async fn delete_batch(
        &self,
        context: &MutationContext,
        commands: Vec<DeleteClientKey>,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError>;
    async fn budget(&self, id: &ClientApiKeyId) -> Result<ClientBudgetStatus, AdminError>;
    async fn update_budget_limits(
        &self,
        context: &MutationContext,
        command: UpdateClientKeyBudgetLimits,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<ClientApiKeyId, AdminError>;
    async fn reset_budget(
        &self,
        context: &MutationContext,
        command: ResetClientKeyBudget,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<ClientApiKeyId, AdminError>;
}

pub(crate) struct DefaultClientKeyService {
    providers: crate::ports::provider::ProviderAdminRegistry,
    store: Arc<dyn ClientKeyStore>,
    snapshot: Arc<dyn SnapshotControl>,
}

impl DefaultClientKeyService {
    #[must_use]
    pub(crate) fn new(
        store: Arc<dyn ClientKeyStore>,
        snapshot: Arc<dyn SnapshotControl>,
        providers: crate::ports::provider::ProviderAdminRegistry,
    ) -> Self {
        Self {
            store,
            snapshot,
            providers,
        }
    }

    fn validate_profile(
        &self,
        kind: &ProviderKind,
        profile: Option<&OpaqueProviderData>,
    ) -> Result<(), AdminError> {
        let provider = self
            .providers
            .require(kind)
            .map_err(|error| super::map_provider_error(error, "client profile"))?;
        if let Some(profile) = profile {
            provider
                .preview_key_client_profile(profile, None)
                .map_err(|error| super::map_provider_error(error, "client profile"))?;
        }
        Ok(())
    }

    fn batch_profile_merger(
        &self,
        command: &BatchUpdateClientKeys,
    ) -> Result<BatchClientKeyProfileMerger, AdminError> {
        validate_request_profiles(
            command
                .request_profile_override_updates
                .values()
                .map(Option::as_ref),
        )?;
        let seed_owner = command
            .installation_seed
            .map(|_| self.providers.installation_seed_owner())
            .transpose()
            .map_err(|error| super::map_provider_error(error, "client profile"))?;
        let kinds = command
            .request_profile_override_updates
            .keys()
            .chain(seed_owner)
            .collect::<BTreeSet<_>>();
        let mut changes = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let provider = self
                .providers
                .require(kind)
                .map_err(|error| super::map_provider_error(error, "client profile"))?;
            let update = command.request_profile_override_updates.get(kind).cloned();
            let seed = command
                .installation_seed
                .filter(|_| seed_owner == Some(kind));
            // 先校验输入，行锁内只依据各把密钥的现值完成合并
            if let Some(Some(profile)) = update.as_ref() {
                provider
                    .merge_batch_key_profile(None, update.as_ref(), seed)
                    .and_then(|_| provider.preview_key_client_profile(profile, None))
                    .map_err(|error| super::map_provider_error(error, "client profile"))?;
            }
            changes.push((kind.clone(), provider, update, seed));
        }
        Ok(Box::new(move |profiles| {
            for (kind, provider, update, seed) in &changes {
                let next = provider
                    .merge_batch_key_profile(profiles.get(kind), update.as_ref(), *seed)
                    .map_err(|error| {
                        AdminStoreError::new(
                            AdminStoreErrorKind::Invalid,
                            "client profile",
                            "invalid stored client profile",
                        )
                        .with_source(error)
                    })?;
                if let Some(profile) = next {
                    profiles.insert(kind.clone(), profile);
                } else {
                    profiles.remove(kind);
                }
            }
            Ok(())
        }))
    }
}

#[async_trait]
impl ClientKeyService for DefaultClientKeyService {
    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateClientKeys,
    ) -> Result<crate::model::Revision, AdminError> {
        const MAX_KEYS: usize = 1000;
        if command.ids.is_empty()
            || command.ids.len() > MAX_KEYS
            || command
                .ids
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != command.ids.len()
        {
            return Err(KeyError::BatchSelectionInvalid { limit: MAX_KEYS }.into());
        }
        if !command.has_changes() {
            return Err(KeyError::BatchChangesRequired.into());
        }
        if let Some(groups) = &command.group_ids {
            crate::model::client_keys::validate_group_ids(groups)
                .map_err(|_| KeyError::GroupsInvalid)?;
        }
        let merge_profiles = self.batch_profile_merger(&command)?;
        let revision = self
            .store
            .batch_update_client_keys(command, merge_profiles, context)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?;
        publish_committed(self.snapshot.as_ref(), revision).await?;
        Ok(revision)
    }

    async fn budget_reference_accounts(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
        search: &str,
        after: &str,
    ) -> Result<BudgetReferenceAccountPage, AdminError> {
        self.store
            .budget_reference_accounts(id, search.trim(), after)
            .await
            .map_err(|error| map_store_error(error, "client API key"))
    }

    async fn budget_window(
        &self,
        id: &ClientApiKeyId,
        period: ClientKeyBudgetWindowPeriod,
    ) -> Result<ClientKeyBudgetWindow, AdminError> {
        self.store
            .client_key_budget_window(id, period)
            .await
            .map_err(|error| map_store_error(error, "client API key"))
    }

    async fn set_budget_window(
        &self,
        context: &MutationContext,
        command: SetClientKeyBudgetWindow,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<u64, AdminError> {
        if command
            .window
            .is_some_and(|window| window.starts_at >= window.ends_at)
        {
            return Err(KeyError::BudgetWindowInvalid.into());
        }
        self.store
            .set_client_key_budget_window(command, origin, context)
            .await
            .map_err(|error| map_store_error(error, "client API key"))
    }

    async fn get(&self, id: &ClientApiKeyId) -> Result<ClientKeyRecord, AdminError> {
        self.store
            .get_client_key(id)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?
            .ok_or_else(|| KeyError::NotFound.into())
    }

    async fn budget(&self, id: &ClientApiKeyId) -> Result<ClientBudgetStatus, AdminError> {
        self.store
            .client_key_budget(id)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?
            .ok_or_else(|| KeyError::NotFound.into())
    }

    async fn update_budget_limits(
        &self,
        context: &MutationContext,
        command: UpdateClientKeyBudgetLimits,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<ClientApiKeyId, AdminError> {
        if command.daily_limit_usd.is_none() && command.weekly_limit_usd.is_none() {
            return Err(KeyError::BudgetLimitRequired.into());
        }
        let id = command.id.clone();
        if let Some(revision) = self
            .store
            .update_client_key_budget_limits(command, origin, context)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?
        {
            publish_committed(self.snapshot.as_ref(), revision).await?;
        }
        Ok(id)
    }

    async fn reset_budget(
        &self,
        context: &MutationContext,
        command: ResetClientKeyBudget,
        origin: ClientKeyBudgetMutationOrigin,
    ) -> Result<ClientApiKeyId, AdminError> {
        let id = command.id.clone();
        self.store
            .reset_client_key_budget(command, origin, context)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?;
        Ok(id)
    }

    async fn list(&self, query: ClientKeyListQuery) -> Result<ClientKeyPage, AdminError> {
        validate_cursor(query.cursor.as_ref(), query.sort)?;
        self.store
            .list_client_keys(query)
            .await
            .map_err(|error| map_store_error(error, "client API key"))
    }

    async fn list_options(
        &self,
        query: ClientKeyOptionsQuery,
    ) -> Result<ClientKeyOptionsPage, AdminError> {
        validate_cursor(query.cursor.as_ref(), ClientKeyOptionsQuery::SORT)?;
        self.store
            .list_client_key_options(query)
            .await
            .map_err(|error| map_store_error(error, "client API key"))
    }

    async fn reveal(&self, id: &ClientApiKeyId) -> Result<ClientKeySecret, AdminError> {
        self.store
            .reveal_client_key(id)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?
            .ok_or_else(|| KeyError::NotFound.into())
    }

    async fn create(
        &self,
        context: &MutationContext,
        command: CreateClientKey,
    ) -> Result<CreatedClientKey, AdminError> {
        if !command.validity.is_valid() {
            return Err(KeyError::ValidityInvalid.into());
        }
        crate::model::client_keys::validate_group_ids(&command.group_ids)
            .map_err(|_| KeyError::GroupsInvalid)?;
        validate_request_profiles(command.request_profile_overrides.values().map(Some))?;
        for (provider, profile) in &command.request_profile_overrides {
            self.validate_profile(provider, Some(profile))?;
        }
        validate_peer_sharing(command.peer_sharing, &command.group_ids)?;
        let id = ClientApiKeyId::new(format!("key_{}", Uuid::now_v7().simple()))
            .map_err(|_| AdminError::internal("创建 Client API Key ID 失败"))?;
        let plaintext = if let Some(key) = command.custom_key {
            key.expose_for_auth().to_owned()
        } else {
            generate_key()
        };
        let (config_revision, record) = self
            .store
            .create_client_key(
                NewClientKey {
                    validity: command.validity,
                    peer_sharing: command.peer_sharing,
                    request_profile_overrides: command.request_profile_overrides,
                    id,
                    name: command.name,
                    label: command.label,
                    group_ids: command.group_ids,
                    limits: command.limits,
                    budget: command.budget,
                    plaintext: plaintext.clone(),
                },
                context,
            )
            .await
            .map_err(map_client_key_write_error)?;
        publish_committed(self.snapshot.as_ref(), config_revision).await?;
        Ok(CreatedClientKey {
            config_revision,
            secret: ClientKeySecret::new(record, plaintext),
        })
    }

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateClientKey,
    ) -> Result<ClientKeyMutation, AdminError> {
        crate::model::client_keys::validate_group_ids(&command.group_ids)
            .map_err(|_| KeyError::GroupsInvalid)?;
        if command.validity.is_some_and(|range| !range.is_valid()) {
            return Err(KeyError::ValidityInvalid.into());
        }
        validate_request_profiles(
            command
                .request_profile_override_updates
                .values()
                .map(Option::as_ref),
        )?;
        for (provider, profile) in &command.request_profile_override_updates {
            self.validate_profile(provider, profile.as_ref())?;
        }
        if let Some(sharing) = command.peer_sharing {
            validate_peer_sharing(sharing, &command.group_ids)?;
        }
        let id = command.id.clone();
        let (config_revision, record) = self
            .store
            .update_client_key(command, context)
            .await
            .map_err(map_client_key_write_error)?;
        publish_committed(self.snapshot.as_ref(), config_revision).await?;
        Ok(ClientKeyMutation {
            config_revision,
            record: Some(record),
            id,
        })
    }

    async fn set_enabled(
        &self,
        context: &MutationContext,
        command: SetClientKeyEnabled,
    ) -> Result<ClientKeyMutation, AdminError> {
        let id = command.id.clone();
        let (config_revision, record) =
            self.store
                .set_client_key_enabled(command, context)
                .await
                .map_err(|error| map_store_error(error, "client API key"))?;
        publish_committed(self.snapshot.as_ref(), config_revision).await?;
        Ok(ClientKeyMutation {
            config_revision,
            record: Some(record),
            id,
        })
    }

    async fn delete_batch(
        &self,
        context: &MutationContext,
        commands: Vec<DeleteClientKey>,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError> {
        super::validate_delete_ids(commands.iter().map(|command| command.id.as_str()))?;
        let results = self
            .store
            .delete_client_keys(commands, context)
            .await
            .map_err(|error| map_store_error(error, "client API key"))?;
        super::publish_deletions(self.snapshot.as_ref(), results, map_delete_error).await
    }
}

fn map_client_key_write_error(error: AdminStoreError) -> AdminError {
    match error.kind() {
        AdminStoreErrorKind::Conflict => KeyError::AlreadyExists.into(),
        _ => map_store_error(error, "client API key"),
    }
}

fn validate_cursor(
    cursor: Option<&ClientKeyCursor>,
    sort: ClientKeySort,
) -> Result<(), AdminError> {
    let Some(cursor) = cursor else {
        return Ok(());
    };
    if cursor.sort != sort {
        return Err(KeyError::CursorSortMismatch.into());
    }
    cursor
        .value
        .validate_for(sort.field)
        .map_err(|_| KeyError::CursorInvalid.into())
}

// 原生与插件创建共用相同的密钥生成规则
pub(super) fn generate_key() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("sk_{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn validate_peer_sharing(
    sharing: gateway_core::policy::ClientPeerSharing,
    groups: &[gateway_core::routing::AccountGroupId],
) -> Result<(), AdminError> {
    sharing.validate(!groups.is_empty()).map_err(|error| {
        use gateway_core::policy::ClientPeerSharingError;
        match error {
            ClientPeerSharingError::MissingGroupScope => KeyError::SharingGroupsRequired.into(),
            ClientPeerSharingError::PlansWithoutPool => KeyError::SharingPoolRequired.into(),
        }
    })
}

fn map_delete_error(error: AdminStoreError) -> AdminError {
    if error.kind() != AdminStoreErrorKind::Conflict {
        return map_store_error(error, "client API key");
    }
    let problem = match error.resource() {
        PLUGIN_OWNERSHIP => KeyError::PluginManaged,
        PLUGIN_TASK_BINDING => KeyError::TaskBound,
        _ => KeyError::InUse,
    };
    AdminError::from(problem).with_source(error)
}
