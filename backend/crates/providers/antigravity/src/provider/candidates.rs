//! 从本地目录、凭据版本、额度和租约信号构建本轮候选

use super::AntigravityProvider;
use crate::{
    credential::quota::CandidateQuota,
    transport::{Catalog, unsent},
};
use gateway_core::{
    account::{
        AccountCandidate, AccountSelectionContext, AccountStatus, CredentialRevision,
        ProviderAccount, ProviderAccountId, RotationStrategy,
    },
    engine::{
        AttemptContext,
        scheduling::{Ownership, Snapshot},
    },
    error::{ProviderError, ProviderErrorKind as Kind},
    provider_ports::{
        ProviderConcurrencyPool, ProviderCooldownScope, ProviderSessionAffinityState,
        session_migration_blocked,
    },
    routing::UpstreamModelId,
};
use std::{collections::BTreeMap, sync::Arc, time::SystemTime};

#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    Model,
    Search,
    Warmup {
        account: &'a ProviderAccount,
        group: &'a str,
    },
}

pub(super) struct CandidateState<'a> {
    pub(super) affinity: Option<ProviderSessionAffinityState<'a>>,
    pub(super) binding_eligible: bool,
    pub(super) assignment_cursor: Option<u64>,
    pub(super) quotas: BTreeMap<ProviderAccountId, CandidateQuota>,
    pub(super) models: BTreeMap<ProviderAccountId, CatalogModel>,
}

pub(super) struct CatalogModel {
    revision: CredentialRevision,
    pub(super) route: Option<crate::transport::Route>,
    pub(super) reasoning_effort: Option<String>,
}

impl CatalogModel {
    // 账号模型权限与代理可独立于目录和凭据版本变更，提交前按重读结果复核
    pub(super) fn allows(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
        ctx: &AttemptContext,
    ) -> bool {
        self.revision == account.revision()
            && (ctx.is_diagnostic_required_account()
                || account.model_access().allows(model.as_str()))
            && !ctx.excludes_proxy(account.outbound_proxy())
    }
}

impl AntigravityProvider {
    pub(super) async fn load_candidates<'a>(
        &self,
        model: &UpstreamModelId,
        ctx: &AttemptContext,
        target: Target<'_>,
        method: &'static str,
        affinity: Option<ProviderSessionAffinityState<'a>>,
    ) -> Result<Snapshot<CandidateState<'a>>, ProviderError> {
        let bound_account = affinity
            .as_ref()
            .and_then(ProviderSessionAffinityState::bound_account);
        let required = ctx.required_account();
        let diagnostic = ctx.is_diagnostic_required_account();
        let search = matches!(target, Target::Search);
        let warmup_group = match target {
            Target::Warmup { group, .. } => Some(group),
            _ => None,
        };
        let (accounts, models) = if diagnostic {
            if search {
                return Err(ProviderError::invalid_request(
                    "Web search requires an account model catalog.",
                ));
            }
            let id = required.ok_or_else(|| unsent(Kind::NoEligibleAccount))?;
            let account = self
                .accounts
                .get_account(id)
                .await
                .map_err(super::unavailable)?
                .filter(|account| account.provider() == &self.kind)
                .ok_or_else(|| unsent(Kind::NoEligibleAccount))?;
            let revisions = BTreeMap::from([(
                id.clone(),
                CatalogModel {
                    revision: account.revision(),
                    reasoning_effort: None,
                    route: None,
                },
            )]);
            (vec![account], revisions)
        } else {
            let revisions = self.catalog_revisions(model, ctx, target, method).await?;
            let ids: Vec<_> = revisions.keys().cloned().collect();
            let accounts = self
                .accounts
                .list_for_provider_accounts(&self.kind, &ids)
                .await
                .map_err(super::unavailable)?;
            if session_migration_blocked(
                ctx.account_selection_policy(),
                &self.kind,
                bound_account,
                &accounts,
                self.accounts.as_ref(),
            )
            .await
            .map_err(super::unavailable)?
            {
                return Err(ProviderError::session_migration_blocked());
            }
            if ids.is_empty() && search {
                return Err(ProviderError::invalid_request(
                    gateway_core::validation::WEB_SEARCH_UNAVAILABLE_MESSAGE,
                ));
            }
            if ids.is_empty() {
                return Err(unsent(Kind::NoEligibleAccount));
            }
            (accounts, revisions)
        };
        let ids: Vec<_> = accounts
            .iter()
            .map(|account| account.id().clone())
            .collect();
        let mut quotas = match self
            .quota
            .scheduling(&accounts, model.as_str(), warmup_group)
            .await
        {
            Ok(quotas) => quotas,
            // 固定探测绕过额度门槛，读取不到套餐快照也应能继续
            Err(_) if diagnostic => BTreeMap::new(),
            Err(error) => return Err(super::unavailable(error)),
        };
        let scheduling = self
            .leases
            .load_state(
                ctx.client_api_key_ref(),
                &self.kind,
                &ids,
                ProviderConcurrencyPool::Shared,
            )
            .await
            .map_err(super::unavailable)?;
        let mut excluded = ctx.excluded_accounts().clone();
        if ctx.account_scope().is_some() || warmup_group.is_some() {
            let scope = ProviderCooldownScope::upstream_model(model.clone());
            let (account_cooldowns, model_cooldowns) = tokio::join!(
                self.cooldowns.read_many(&ids),
                self.cooldowns.read_scoped_many(&ids, &scope)
            );
            let now = SystemTime::now();
            for ((account, local), model_cooldown) in
                accounts.iter().zip(account_cooldowns).zip(model_cooldowns)
            {
                let revision = account.revision();
                let local = local.map_err(super::unavailable)?;
                let model_cooldown = model_cooldown.map_err(super::unavailable)?;
                if local.is_some_and(|cooldown| {
                    cooldown.credential_revision() == revision
                        && cooldown.scheduling_state().is_active(now)
                }) || model_cooldown.is_some_and(|cooldown| {
                    cooldown.credential_revision() == revision && cooldown.until() > now
                }) {
                    excluded.insert(account.id().clone());
                }
            }
        }
        let now = SystemTime::now();
        let mut candidates = Vec::new();
        let mut model_exhausted = false;
        for account in accounts {
            if models
                .get(account.id())
                .is_none_or(|entry| !entry.allows(&account, model, ctx))
            {
                continue;
            }
            let quota = quotas.get_mut(account.id()).filter(|_| !diagnostic);
            // 预热必须能用同版本额度快照复核目标分组
            if warmup_group.is_some()
                && (quota.is_none() || account.authentication_kind() != "oauth")
            {
                continue;
            }
            if quota.as_ref().is_some_and(|q| q.exhausted) {
                model_exhausted |= !excluded.contains(account.id())
                    && matches!(
                        account.status_projection(now, None).status,
                        AccountStatus::Normal | AccountStatus::QuotaExhausted
                    );
                continue;
            }
            let (failure_rate, first_output_latency) =
                self.feedback.scheduling_signals(&self.kind, account.id());
            let mut signals = scheduling
                .signals()
                .get(account.id())
                .cloned()
                .ok_or_else(|| unsent(Kind::ProviderInfrastructureUnavailable))?
                .with_runtime_health(failure_rate, first_output_latency)
                .with_provider_quota(quota.and_then(|q| q.signals.take()));
            signals.recent_requests =
                self.feedback
                    .recent_requests(&self.kind, account.id(), Some(model.as_str()));
            candidates.push(AccountCandidate {
                account,
                signals,
                inherited_concurrency: None,
                planned_weekly_reset: None,
            });
        }
        if candidates.is_empty() && model_exhausted {
            return Err(unsent(Kind::AccountPoolQuotaExhausted).with_diagnostic(
                gateway_core::error::ProviderDiagnostic::new("网关可选账号对此模型的额度均已用完"),
            ));
        }
        let mut context =
            AccountSelectionContext::new(ctx.account_selection_policy(), ctx.account_eligibility());
        context.now = now;
        context.excluded_accounts = excluded;
        context.preferred_account = required.cloned();
        context.bound_session_account = bound_account.cloned();
        context.account_scope = ctx.account_scope().cloned();
        if let Some(affinity) = &affinity {
            affinity.apply_preference(&mut context);
        }
        let binding_eligible = affinity
            .as_ref()
            .is_some_and(|affinity| affinity.binding_eligible(&candidates, &context));
        // 排队重查只读游标，成功准入后才与会话绑定一起提交
        let assignment_cursor =
            if context.policy.strategy() == RotationStrategy::RoundRobin && required.is_none() {
                Some(
                    self.session_affinity
                        .round_robin_cursor(&self.kind, ctx.client_api_key_ref())
                        .await
                        .map_err(super::unavailable)?,
                )
            } else {
                None
            };
        context.round_robin_cursor =
            assignment_cursor.unwrap_or_else(|| scheduling.round_robin_cursor());
        Ok(Snapshot {
            candidates,
            context,
            ownership: Ownership {
                bound: bound_account.cloned(),
                pinned: required.cloned(),
                follow: None,
            },
            state: CandidateState {
                affinity,
                binding_eligible,
                assignment_cursor,
                quotas,
                models,
            },
            queued_only: None,
            projected: None,
        })
    }

    async fn catalog_revisions(
        &self,
        model: &UpstreamModelId,
        ctx: &AttemptContext,
        target: Target<'_>,
        method: &'static str,
    ) -> Result<BTreeMap<ProviderAccountId, CatalogModel>, ProviderError> {
        let required = ctx.required_account();
        let mut revisions = BTreeMap::new();
        // 后台按账号逐个预热，每次只读取这个账号当前凭据和套餐对应的目录
        let catalogs = if let Target::Warmup { account, .. } = target {
            let Some((observation, document)) = self
                .accounts
                .load_local_catalog(account)
                .await
                .map_err(super::unavailable)?
            else {
                return Ok(revisions);
            };
            if observation.etag.as_deref() != Some(self.catalog.catalog_etag(account)) {
                return Ok(revisions);
            }
            let catalog: Catalog = serde_json::from_slice(&document).map_err(super::unavailable)?;
            vec![(vec![observation], Arc::new(catalog))]
        } else {
            self.catalog.catalogs().await?
        };
        for (observations, catalog) in catalogs {
            let supports = if matches!(target, Target::Search) {
                catalog
                    .web_search_model()
                    .is_some_and(|id| id == model.as_str())
            } else {
                catalog
                    .models
                    .get(model.as_str())
                    .is_some_and(|model| model.supports_method(method))
            };
            if !supports {
                continue;
            }
            let reasoning_effort = catalog
                .models
                .get(model.as_str())
                .and_then(crate::transport::Model::thinking_level)
                .map(str::to_ascii_lowercase);
            for observation in observations {
                let account_id = observation.account_id;
                if required.is_none_or(|id| id == &account_id)
                    && ctx.account_scope().map_or(required.is_some(), |scope| {
                        scope.allows_model(&account_id, model.as_str())
                    })
                {
                    revisions.insert(
                        account_id,
                        CatalogModel {
                            revision: observation.revision,
                            route: Some(catalog.route.clone()),
                            reasoning_effort: reasoning_effort.clone(),
                        },
                    );
                }
            }
        }
        Ok(revisions)
    }
}
