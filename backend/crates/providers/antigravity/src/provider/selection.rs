//! 向 Core 提供 Antigravity 候选，取得租约后复核凭据并原子认领会话

use super::{
    AntigravityProvider,
    candidates::{CandidateState, CatalogModel, Target},
};
use crate::{credential::Authentication, transport::unsent};
use gateway_admin::model::provider_credentials::resolve_observed_plan;
use gateway_core::{
    account::{
        AccountCapacitySnapshot, AccountHistorySnapshot, AccountRelation, AccountSelection,
        AccountSelectionContext, AccountStatus, PreferredAccountSelection, ProviderAccount,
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
    },
    routing::UpstreamModelId,
};
use std::time::SystemTime;

pub(super) struct SelectedAccount {
    pub(super) route: Option<crate::transport::Route>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) account: ProviderAccount,
    pub(super) capacity: Option<AccountCapacitySnapshot>,
    pub(super) material: Authentication,
    pub(super) snapshot: AccountHistorySnapshot,
    pub(super) affinity_relation: AccountRelation,
}

struct AntigravitySchedule<'a> {
    provider: &'a AntigravityProvider,
    model: &'a UpstreamModelId,
    ctx: &'a AttemptContext,
    affinity_key: Option<&'a ProviderSessionAffinityKey>,
    target: Target<'a>,
    method: &'static str,
}

impl AntigravityProvider {
    pub(super) async fn select_account(
        &self,
        model: &UpstreamModelId,
        ctx: &AttemptContext,
        affinity_key: Option<&ProviderSessionAffinityKey>,
        target: Target<'_>,
        method: &'static str,
    ) -> Result<Admitted<SelectedAccount>, ProviderError> {
        let input = ScheduleInput::from_attempt(
            ctx,
            &self.kind,
            Some(model.as_str()),
            self.leases.as_ref(),
            &self.waiting,
        );
        let adapter = AntigravitySchedule {
            provider: self,
            model,
            ctx,
            affinity_key: affinity_key.filter(|_| !ctx.is_diagnostic_required_account()),
            target,
            method,
        };
        schedule(input, adapter).await.map_err(schedule_error)
    }
}

impl<'a> ScheduleAdapter for AntigravitySchedule<'a> {
    type State = CandidateState<'a>;
    type Prepared = CatalogModel;
    type Output = SelectedAccount;
    type Error = ProviderError;

    async fn snapshot(&mut self, _: Scope<'_>) -> Result<Snapshot<Self::State>, ProviderError> {
        let affinity = match self.affinity_key {
            Some(key) => Some(ProviderSessionAffinityState::new(
                key,
                self.provider
                    .session_affinity
                    .load(&self.provider.kind, key)
                    .await
                    .map_err(super::unavailable)?,
                self.ctx.account_selection_policy(),
            )),
            None => None,
        };
        self.provider
            .load_candidates(self.model, self.ctx, self.target, self.method, affinity)
            .await
    }

    async fn prepare(
        &mut self,
        state: &mut Self::State,
        _: &mut AccountSelectionContext,
        selection: AccountSelection<'_>,
    ) -> Result<Option<CatalogModel>, ProviderError> {
        Ok(state.models.remove(selection.candidate().account.id()))
    }

    async fn commit(
        &mut self,
        mut state: Self::State,
        model: CatalogModel,
        admission: Admission<'_>,
    ) -> Result<Option<SelectedAccount>, ProviderError> {
        let account = &admission.selection.candidate().account;
        let current = self
            .provider
            .credentials
            .current(account.id())
            .await
            .map_err(super::unavailable)?;
        if account.quota_settings() != current.account.quota_settings()
            || !model.allows(&current.account, self.model, self.ctx)
            || (!self.ctx.is_diagnostic_required_account()
                && current
                    .account
                    .status_projection(SystemTime::now(), None)
                    .status
                    != AccountStatus::Normal)
        {
            return Ok(None);
        }
        let material = self.provider.credentials.authentication(&current)?;
        let selected = if let Target::Warmup {
            account: planned, ..
        } = self.target
        {
            if !matches!(material, Authentication::OAuth(_))
                || planned.id() != current.account.id()
                || planned.revision() != current.account.revision()
                || planned.plan_type() != current.account.plan_type()
                || planned.quota_settings() != current.account.quota_settings()
            {
                return Ok(None);
            }
            // 客户端按重读后的账号决定是否发送付费授权，只关闭本次预热
            current.account.with_auto_use_quota_credits(false)
        } else {
            current.account
        };
        let mut snapshot = AccountHistorySnapshot::from_account(&selected);
        if let Some(quota) = state.quotas.remove(account.id()) {
            snapshot.plan_type_display_snapshot = resolve_observed_plan(
                &mut snapshot.plan_type_snapshot,
                quota.plan_type.as_deref(),
                quota.plan_display.as_deref(),
            )
            .map(str::to_owned);
        }
        let affinity_relation = AccountRelation::from_binding(
            state
                .affinity
                .as_ref()
                .and_then(ProviderSessionAffinityState::bound_account),
            account.id(),
        );
        let claim = state.affinity.as_ref().map(|affinity| {
            affinity.claim(
                account.id(),
                state.binding_eligible,
                self.ctx.required_account().is_some(),
            )
        });
        // 临时分流、亲和命中和显式选号均不占轮询位置
        let assignment = match state.assignment_cursor {
            Some(cursor)
                if !admission.selection.is_policy_choice()
                    && admission.selection.preferred() != PreferredAccountSelection::Hit
                    && claim.is_none_or(|claim| claim.account == account.id()) =>
            {
                Some(ProviderAccountAdmission::RoundRobin {
                    client_key: self.ctx.client_api_key_ref(),
                    cursor,
                    session: claim,
                })
            }
            _ => claim.map(ProviderAccountAdmission::Session),
        };
        if let Some(assignment) = assignment
            && !self
                .provider
                .session_affinity
                .admit_account(&self.provider.kind, assignment)
                .await
                .map_err(super::unavailable)?
        {
            return Ok(None);
        }
        Ok(Some(SelectedAccount {
            reasoning_effort: model.reasoning_effort,
            route: model.route,
            account: selected,
            snapshot,
            capacity: admission
                .capacity
                .map(AccountCapacitySnapshot::with_acquired_request),
            material,
            affinity_relation,
        }))
    }

    fn unavailable(&self, _: &Snapshot<Self::State>) -> ProviderError {
        unsent(Kind::NoEligibleAccount)
    }

    fn no_alternative(error: &ProviderError) -> bool {
        matches!(
            error.kind(),
            Kind::NoEligibleAccount | Kind::AccountCapacityUnavailable
        )
    }
}

fn schedule_error(error: ScheduleError<ProviderError>) -> ProviderError {
    match error {
        ScheduleError::Platform(error) | ScheduleError::Admission(error) => error,
        ScheduleError::Policy(AccountPolicyError::Filtered) => unsent(Kind::RequestPolicyDenied)
            .with_diagnostic(
                ProviderDiagnostic::new(AccountPolicyError::Filtered.to_string())
                    .with_classification("account_selection", "account_policy_filtered"),
            ),
        ScheduleError::Policy(AccountPolicyError::Rejected) => unsent(Kind::RequestPolicyDenied),
        ScheduleError::Policy(AccountPolicyError::Fault) => {
            ProviderError::account_policy_unavailable()
        }
        ScheduleError::Policy(AccountPolicyError::StaleCandidate) => {
            unsent(Kind::NoEligibleAccount)
        }
        ScheduleError::Queue(reason) => unsent(reason.provider_kind()),
        ScheduleError::Capacity { retry_after } => {
            let error = unsent(Kind::AccountCapacityUnavailable);
            match retry_after {
                Some(delay) => error.with_retry_after(delay),
                None => error,
            }
        }
        ScheduleError::Store(error) => super::unavailable(error),
        ScheduleError::Cancelled => unsent(Kind::Cancelled),
        ScheduleError::Timeout => unsent(Kind::Timeout),
    }
}
