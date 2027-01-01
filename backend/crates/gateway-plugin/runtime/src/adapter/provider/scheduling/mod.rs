//! 为统一调度器按轮读取本实例账号，获取租约后才能读取选中凭据并提交亲和

mod candidates;

use std::{collections::BTreeMap, sync::Arc};

use gateway_admin::{
    model::{
        AdminError, AdminErrorKind,
        plugin_provider::{ProviderCredentialRequest, ProviderExecutionCheck},
    },
    ports::plugin_resources::PluginResourceAccess,
};
use gateway_core::{
    account::{
        AccountCapacitySnapshot, AccountRelation, AccountSelection, AccountSelectionContext,
        PreferredAccountSelection, ProviderAccount, ProviderAccountId,
    },
    engine::{
        AttemptContext,
        policy::AccountPolicyError,
        scheduling::{
            Admission, Admitted, ScheduleAdapter, ScheduleError, ScheduleInput, Scope, Snapshot,
            schedule,
        },
    },
    error::{ProviderDiagnostic, ProviderError, ProviderErrorKind as Kind},
    provider_ports::{
        ProviderAccountAdmission, ProviderSessionAffinityKey, ProviderSessionAffinityState,
        ProviderStoreError,
    },
    routing::{ContributedModel, FrozenAccountScope, UpstreamModelId},
};
use secrecy::SecretString;
use sha2::{Digest, Sha256};

use super::{PluginProvider, reject};
use crate::adapter::upstream_adapter::failure::authorization_error;

pub(super) struct Selected {
    pub(super) account: ProviderAccount,
    pub(super) capacity: Option<AccountCapacitySnapshot>,
    pub(super) relation: AccountRelation,
    pub(super) check: ProviderExecutionCheck,
    pub(super) credential: SecretString,
}

struct Eligibility {
    revision: u64,
    proxy_id: Option<String>,
    group_ids: Vec<String>,
}

struct State<'a> {
    targets: BTreeMap<ProviderAccountId, Eligibility>,
    affinity: Option<ProviderSessionAffinityState<'a>>,
    binding_eligible: bool,
    cursor: Option<u64>,
}

struct Scheduler<'a> {
    provider: &'a PluginProvider,
    access: Arc<dyn PluginResourceAccess>,
    context: &'a AttemptContext,
    scope: &'a Arc<FrozenAccountScope>,
    model: Option<(&'a UpstreamModelId, &'a ContributedModel)>,
    pinned: Option<&'a ProviderAccountId>,
    key: Option<&'a ProviderSessionAffinityKey>,
}

impl PluginProvider {
    pub(super) async fn select_account(
        &self,
        context: &AttemptContext,
        scope: &Arc<FrozenAccountScope>,
        model: Option<(&UpstreamModelId, &ContributedModel)>,
        session: Option<&str>,
        bound: Option<&ProviderAccountId>,
    ) -> Result<Admitted<Selected>, ProviderError> {
        if let (Some(required), Some(bound)) = (context.required_account(), bound)
            && required != bound
        {
            return Err(reject(Kind::NoEligibleAccount));
        }
        let input = ScheduleInput::from_attempt(
            context,
            &self.provider,
            model.map(|(id, _)| id.as_str()),
            self.leases.as_ref(),
            &self.queue,
        );
        let key = session
            .zip(model)
            .filter(|_| !context.is_diagnostic_required_account())
            .map(|(session, (model_id, _))| {
                let mut hash = Sha256::new();
                for part in [
                    &self.instance_id,
                    &self.contribution_id,
                    context.client_api_key_ref().as_str(),
                    model_id.as_str(),
                    session,
                ] {
                    hash.update((part.len() as u64).to_be_bytes());
                    hash.update(part.as_bytes());
                }
                ProviderSessionAffinityKey::try_new(hex::encode(hash.finalize()))
            })
            .transpose()
            .map_err(store_error)?;
        let adapter = Scheduler {
            provider: self,
            context,
            scope,
            model,
            pinned: bound.or(context.required_account()),
            key: key.as_ref(),
            access: self
                .callbacks
                .provider_access()
                .map_err(|_| reject(Kind::ProviderInfrastructureUnavailable))?,
        };
        schedule(input, adapter).await.map_err(schedule_error)
    }
}

impl<'a> ScheduleAdapter for Scheduler<'a> {
    type State = State<'a>;
    type Prepared = ProviderExecutionCheck;
    type Output = Selected;
    type Error = ProviderError;

    async fn snapshot(&mut self, scope: Scope<'_>) -> Result<Snapshot<Self::State>, ProviderError> {
        self.candidates(scope).await
    }

    async fn prepare(
        &mut self,
        state: &mut Self::State,
        _: &mut AccountSelectionContext,
        selection: AccountSelection<'_>,
    ) -> Result<Option<Self::Prepared>, ProviderError> {
        let account = &selection.candidate().account;
        Ok(state
            .targets
            .remove(account.id())
            .map(|access| ProviderExecutionCheck {
                account_id: account.id().as_str().to_owned(),
                credential_revision: account.revision().get(),
                account_revision: access.revision,
                client_key_id: self.context.client_api_key_ref().as_str().to_owned(),
                provider_id: self.provider.provider.as_str().to_owned(),
                model_id: self.model.map(|(id, _)| id.as_str().to_owned()),
                catalog_revision: self.provider.catalog_revision,
                proxy_id: access.proxy_id,
                group_ids: access.group_ids,
            }))
    }

    async fn commit(
        &mut self,
        state: Self::State,
        check: Self::Prepared,
        admission: Admission<'_>,
    ) -> Result<Option<Selected>, ProviderError> {
        let account = &admission.selection.candidate().account;
        let owner = self.provider.callbacks.provider_owner();
        self.access
            .authorize_provider_execution(owner, &check)
            .await
            .map_err(authorization_error)?;
        let credential = self
            .access
            .provider_credential(
                owner,
                ProviderCredentialRequest {
                    account_id: check.account_id.clone(),
                    credential_revision: check.credential_revision,
                },
            )
            .await
            .map_err(resource_error)?;
        let claim = state.affinity.as_ref().map(|state_affinity| {
            state_affinity.claim(account.id(), state.binding_eligible, self.pinned.is_some())
        });
        let assignment = match state.cursor {
            Some(cursor)
                if !admission.selection.is_policy_choice()
                    && admission.selection.preferred() != PreferredAccountSelection::Hit
                    && claim.is_none_or(|item| item.account == account.id()) =>
            {
                Some(ProviderAccountAdmission::RoundRobin {
                    client_key: self.context.client_api_key_ref(),
                    cursor,
                    session: claim,
                })
            }
            _ => claim.map(ProviderAccountAdmission::Session),
        };
        if let Some(assignment) = assignment
            && !self
                .provider
                .affinity
                .admit_account(&self.provider.provider, assignment)
                .await
                .map_err(store_error)?
        {
            return Ok(None);
        }
        Ok(Some(Selected {
            check,
            account: account.clone(),
            capacity: admission
                .capacity
                .map(AccountCapacitySnapshot::with_acquired_request),
            relation: AccountRelation::from_binding(
                state
                    .affinity
                    .as_ref()
                    .and_then(ProviderSessionAffinityState::bound_account),
                account.id(),
            ),
            credential,
        }))
    }

    fn unavailable(&self, _: &Snapshot<Self::State>) -> ProviderError {
        reject(Kind::NoEligibleAccount)
    }

    fn no_alternative(error: &ProviderError) -> bool {
        matches!(
            error.kind(),
            Kind::NoEligibleAccount | Kind::AccountCapacityUnavailable
        )
    }
}

fn resource_error(error: AdminError) -> ProviderError {
    let kind = match error.kind() {
        AdminErrorKind::Unauthorized | AdminErrorKind::Forbidden => Kind::PermissionDenied,
        AdminErrorKind::Conflict | AdminErrorKind::NotFound => Kind::NoEligibleAccount,
        _ => Kind::ProviderInfrastructureUnavailable,
    };
    reject(kind).with_source(error)
}

fn store_error(error: ProviderStoreError) -> ProviderError {
    reject(Kind::ProviderInfrastructureUnavailable).with_source(error)
}

fn schedule_error(error: ScheduleError<ProviderError>) -> ProviderError {
    match error {
        ScheduleError::Platform(error) | ScheduleError::Admission(error) => error,
        ScheduleError::Policy(AccountPolicyError::Filtered) => reject(Kind::RequestPolicyDenied)
            .with_diagnostic(
                ProviderDiagnostic::new(AccountPolicyError::Filtered.to_string())
                    .with_classification("account_selection", "account_policy_filtered"),
            ),
        ScheduleError::Policy(AccountPolicyError::Rejected) => reject(Kind::RequestPolicyDenied),
        ScheduleError::Policy(AccountPolicyError::Fault) => {
            ProviderError::account_policy_unavailable().with_retry_prohibited()
        }
        ScheduleError::Policy(AccountPolicyError::StaleCandidate) => {
            reject(Kind::NoEligibleAccount)
        }
        ScheduleError::Queue(reason) => reject(reason.provider_kind()),
        ScheduleError::Capacity { retry_after } => {
            let error = reject(Kind::AccountCapacityUnavailable);
            match retry_after {
                Some(delay) => error.with_retry_after(delay),
                None => error,
            }
        }
        ScheduleError::Store(error) => store_error(error),
        ScheduleError::Cancelled => reject(Kind::Cancelled),
        ScheduleError::Timeout => reject(Kind::Timeout),
    }
}
