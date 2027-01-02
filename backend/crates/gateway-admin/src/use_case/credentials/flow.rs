//! 已冻结 Provider 的凭据工作流；Admin 保持事务、审计与发布的唯一所有权

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use gateway_core::{account::ProviderAccountId, routing::ProviderKind, runtime::SnapshotControl};

use crate::{
    model::{
        AdminError, BatchResult, MutationContext, Revision,
        problem::AccountError,
        provider_credentials::{
            AuthorizationCommitResult, AuthorizationReceiptKey, AuthorizationStarted,
            CompleteAuthorization, CredentialChange, CredentialImportCommit,
            CredentialImportResult, CredentialMutationResult, ImportCredentials,
            PrepareCredentialImport, PrepareCredentialRotation, RotateCredential,
            StartAuthorization,
        },
    },
    ports::{
        provider::{AccountFactsChange, ProviderAdmin},
        store::AccountStore,
    },
};

use super::super::{
    commit_authorization, commit_credential_rotation, delete_credentials, map_provider_error,
    map_store_error, pending_authorization, publish_account_changes, publish_committed,
    publish_credentials_and_observe_quota, required_credential, validate_authorization_commit,
    validate_prepared_import, validate_prepared_rotation,
};

pub struct ProviderCredentials {
    provider: Arc<dyn ProviderAdmin>,
    accounts: Arc<dyn AccountStore>,
    proxies: Arc<dyn crate::ports::proxy::ProxyStore>,
    snapshot: Arc<dyn SnapshotControl>,
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
}

impl ProviderCredentials {
    #[must_use]
    pub(crate) fn new(
        provider: Arc<dyn ProviderAdmin>,
        accounts: Arc<dyn AccountStore>,
        proxies: Arc<dyn crate::ports::proxy::ProxyStore>,
        snapshot: Arc<dyn SnapshotControl>,
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    ) -> Self {
        Self {
            provider,
            accounts,
            proxies,
            snapshot,
            upstream_info,
        }
    }
    pub async fn import_document(
        &self,
        command: ImportCredentials,
    ) -> Result<CredentialImportResult, AdminError> {
        self.import_with_task(command, None).await
    }

    pub(crate) async fn import_with_task(
        &self,
        command: ImportCredentials,
        task: Option<crate::model::import_tasks::ImportTaskClaim>,
    ) -> Result<CredentialImportResult, AdminError> {
        let context = command.context;
        let proxy_reservation = super::super::import_proxy_binding(
            self.proxies.as_ref(),
            command.outbound_proxy_id.as_deref(),
        )
        .await?;
        let outbound_proxy = proxy_reservation
            .as_ref()
            .map(|reservation| reservation.binding.clone());
        let prepared = self
            .provider
            .prepare_import(PrepareCredentialImport {
                default_outbound_proxy: outbound_proxy
                    .as_ref()
                    .map(|binding| binding.proxy.clone()),
                document: command.document,
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential import"))?;
        validate_prepared_import(
            self.provider.provider_kind(),
            &prepared,
            "provider credential import",
        )?;
        let result = self
            .accounts
            .commit_credential_import(
                CredentialImportCommit {
                    task,
                    outbound_proxy,
                    prepared,
                    settings: command.settings,
                },
                &context,
            )
            .await
            .map_err(|error| map_store_error(error, "provider credential import"))?;
        drop(proxy_reservation);
        publish_credentials_and_observe_quota(
            self.upstream_info.as_ref(),
            &self.provider,
            &self.accounts,
            self.snapshot.as_ref(),
            result.config_revision,
            AccountFactsChange {
                ids: &result.credential_ids,
                created_ids: &result.created_ids,
            },
            &context.request_id,
        )
        .await?;
        Ok(result)
    }

    pub async fn start_authorization(
        &self,
        command: StartAuthorization,
    ) -> Result<AuthorizationStarted, AdminError> {
        let pending = pending_authorization(
            self.accounts.as_ref(),
            self.proxies.as_ref(),
            self.provider.provider_kind(),
            &command,
            "provider credential",
        )
        .await?;
        self.provider
            .start_authorization(pending)
            .await
            .map_err(|error| map_provider_error(error, "provider authorization"))
    }

    pub async fn rotate(
        &self,
        command: RotateCredential,
    ) -> Result<CredentialMutationResult, AdminError> {
        let context = command.mutation.context;
        let account_id = command.mutation.account_id;
        if command
            .settings
            .as_ref()
            .is_some_and(|settings| settings.account_id != account_id.as_str())
        {
            return Err(AccountError::SettingsTargetMismatch.into());
        }
        let disable_account = command
            .settings
            .as_ref()
            .is_some_and(|settings| !settings.enabled);
        let details = required_credential(
            self.accounts.as_ref(),
            self.provider.provider_kind(),
            &account_id,
            "provider credential rotation",
        )
        .await?;
        let account = details.credential;
        let prepared = self
            .provider
            .prepare_rotation(PrepareCredentialRotation {
                account: account.clone(),
                provider_material: command.provider_material,
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential rotation"))?;
        validate_prepared_rotation(&account, &prepared, "provider credential rotation")?;
        let result = commit_credential_rotation(
            self.accounts.as_ref(),
            prepared,
            command.settings,
            &context,
            "provider credential rotation",
        )
        .await?;
        if disable_account {
            super::super::notify_account_unavailable(
                self.upstream_info.as_deref(),
                self.provider.as_ref(),
                &account_id,
            )
            .await;
        }
        publish_account_changes(
            self.upstream_info.as_deref(),
            self.provider.as_ref(),
            self.snapshot.as_ref(),
            result.config_revision,
            AccountFactsChange::updated(std::slice::from_ref(&result.account_id)),
        )
        .await?;
        Ok(result)
    }
}

impl super::CredentialsService {
    /// 按平台首次出现顺序提交，首个失败后保留剩余记录，结果映射回原始选择顺序
    pub async fn delete(
        &self,
        context: &MutationContext,
        items: Vec<(ProviderKind, ProviderAccountId)>,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError> {
        const MAX_DELETE_ACCOUNTS: usize = 200;
        if !(1..=MAX_DELETE_ACCOUNTS).contains(&items.len())
            || items
                .iter()
                .map(|(_, id)| id)
                .collect::<BTreeSet<_>>()
                .len()
                != items.len()
        {
            return Err(AccountError::DeleteSelectionInvalid {
                limit: MAX_DELETE_ACCOUNTS,
            }
            .into());
        }
        let mut results: Vec<_> = (0..items.len()).map(|_| BatchResult::Skipped).collect();
        let mut groups = BTreeMap::new();
        for (index, (kind, id)) in items.into_iter().enumerate() {
            let (indices, ids) = groups
                .entry(kind)
                .or_insert_with(|| (Vec::new(), Vec::new()));
            indices.push(index);
            ids.push(id);
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_unstable_by_key(|(_, (indices, _))| indices[0]);
        let mut latest = None;
        for (kind, (indices, account_ids)) in groups {
            let result = match self.for_provider(&kind) {
                Ok(scope) => {
                    delete_credentials(
                        self.upstream_info.as_deref(),
                        self.accounts.as_ref(),
                        scope.provider.as_ref(),
                        context,
                        &account_ids,
                        "provider credential",
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            for index in indices {
                results[index] = BatchResult::Completed(result.clone());
            }
            let Ok(revision) = result else { break };
            latest = Some(revision);
        }
        if let Some(revision) = latest {
            publish_committed(self.snapshot.as_ref(), revision).await?;
        }
        Ok(results)
    }

    pub async fn complete_authorization(
        &self,
        kind: &gateway_core::routing::ProviderKind,
        mut command: CompleteAuthorization,
    ) -> Result<CredentialMutationResult, AdminError> {
        let context = command.context.clone();
        let key = AuthorizationReceiptKey::new(kind.clone(), &command.flow_id, &context)?;
        if let Some(result) = self
            .accounts
            .authorization_receipt(&key)
            .await
            .map_err(|error| map_store_error(error, "authorization receipt"))?
        {
            publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
            return Ok(result);
        }
        let scope = self.for_provider(kind)?;
        let provider = &scope.provider;
        let settings = command.settings.take();
        let prepared = provider
            .complete_authorization(command)
            .await
            .map_err(|error| map_provider_error(error, "provider authorization"))?;
        let prepared =
            validate_authorization_commit(kind, &context, prepared, "provider authorization")
                .await?;
        let result = commit_authorization(
            self.accounts.as_ref(),
            prepared,
            key,
            settings,
            &context,
            "provider authorization",
        )
        .await?;
        let result = self
            .publish_authorization(provider, result, &context.request_id)
            .await?;
        Ok(result)
    }

    async fn publish_authorization(
        &self,
        provider: &Arc<dyn ProviderAdmin>,
        outcome: AuthorizationCommitResult,
        request_id: &str,
    ) -> Result<CredentialMutationResult, AdminError> {
        let result = outcome.result;
        if let Some(change) = outcome.change {
            let ids = std::slice::from_ref(&result.account_id);
            let created_ids = (change == CredentialChange::Created)
                .then(|| result.account_id.clone())
                .into_iter()
                .collect();
            let change = AccountFactsChange {
                ids,
                created_ids: &created_ids,
            };
            publish_credentials_and_observe_quota(
                self.upstream_info.as_ref(),
                provider,
                &self.accounts,
                self.snapshot.as_ref(),
                result.config_revision,
                change,
                request_id,
            )
            .await?;
        } else {
            publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        }
        Ok(result)
    }
}
