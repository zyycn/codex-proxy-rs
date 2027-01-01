//! 把本轮授权、冷却、容量和会话事实投影到统一选号上下文

use gateway_admin::model::plugin_provider::ProviderAccount as AccountFacts;
use gateway_core::{
    account::{
        AccountCandidate, AccountConcurrencyLimit, AccountSelectionContext, AccountWeight,
        CredentialRevision, CredentialState, OutboundProxy, ProviderAccount, ProviderAccountId,
        QuotaState, RotationStrategy,
    },
    engine::scheduling::{Ownership, Scope, Snapshot},
    error::{ProviderError, ProviderErrorKind as Kind},
    provider_ports::{ProviderConcurrencyPool, ProviderSessionAffinityState},
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{Eligibility, Scheduler, State, reject, resource_error, store_error};

impl<'a> Scheduler<'a> {
    fn candidate(
        &self,
        facts: AccountFacts,
        now: SystemTime,
    ) -> Result<Option<(ProviderAccount, Eligibility)>, ProviderError> {
        let id = ProviderAccountId::new(&facts.account_id).map_err(|_| reject(Kind::Protocol))?;
        if !facts.enabled
            || self.scope.account_provider(&id) != Some(&self.provider.provider)
            || self.pinned.is_some_and(|pinned| pinned != &id)
            || self.context.excluded_accounts().contains(&id)
            || !self
                .provider
                .registration
                .authentication_kinds
                .contains(&facts.authentication_kind)
        {
            return Ok(None);
        }
        // 当前账号、冻结目录与客户端 Key 的分组授权必须存在同一交集
        let live = |group: &&gateway_core::account::scope::AccountGroupId| {
            facts.group_ids.iter().any(|value| value == group.as_str())
        };
        let group_ids: Vec<_> = match self.model {
            Some((model_id, model)) if model.accounts.contains(&id) => self
                .scope
                .groups_for_model(&id, model_id.as_str())
                .filter(live)
                .map(ToString::to_string)
                .collect(),
            Some(_) => return Ok(None),
            None => self
                .scope
                .groups_for_unidentified_model(&id)
                .filter(live)
                .map(ToString::to_string)
                .collect(),
        };
        if group_ids.is_empty() {
            return Ok(None);
        }
        let timestamp = |ms: i64| {
            UNIX_EPOCH
                .checked_add(Duration::from_millis(ms.max(0) as u64))
                .ok_or_else(|| reject(Kind::Protocol))
        };
        let expires = facts.expires_at_ms.map(timestamp).transpose()?;
        if expires.is_some_and(|end| end <= now)
            || facts
                .unavailable_until_ms
                .map(timestamp)
                .transpose()?
                .is_some_and(|end| end > now)
        {
            return Ok(None);
        }
        let revision = CredentialRevision::new(facts.credential_revision)
            .map_err(|_| reject(Kind::Protocol))?;
        let account = ProviderAccount::new(
            id,
            self.provider.provider.clone(),
            facts.name,
            None,
            facts.authentication_kind,
            revision,
            expires,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_scheduling(
            AccountConcurrencyLimit::new(facts.max_concurrency),
            AccountWeight::DEFAULT,
        )
        .with_rpm_limit(Some(facts.requests_per_minute));
        Ok(Some((
            account,
            Eligibility {
                revision: facts.revision,
                proxy_id: facts.proxy_id,
                group_ids,
            },
        )))
    }

    pub(super) async fn candidates(
        &self,
        scope: Scope<'_>,
    ) -> Result<Snapshot<State<'a>>, ProviderError> {
        let provider = self.provider;
        let ctx = self.context;
        let facts = self
            .access
            .list_provider_accounts(provider.callbacks.provider_owner())
            .await
            .map_err(resource_error)?;
        let policy = ctx.account_selection_policy();
        let affinity = match self.key {
            Some(key) => Some(ProviderSessionAffinityState::new(
                key,
                provider
                    .affinity
                    .load(&provider.provider, key)
                    .await
                    .map_err(store_error)?,
                policy,
            )),
            None => None,
        };
        let bound = affinity
            .as_ref()
            .and_then(ProviderSessionAffinityState::bound_account);
        if !policy.migrate_session_on_account_loss()
            && bound.is_some_and(|id| {
                !facts
                    .iter()
                    .any(|account| account.account_id == id.as_str() && account.enabled)
            })
        {
            return Err(reject(Kind::SessionPolicyRestricted));
        }
        let mut targets = BTreeMap::new();
        let mut proxies = BTreeMap::<String, Option<OutboundProxy>>::new();
        let mut accounts = Vec::new();
        let now = SystemTime::now();
        for fact in facts {
            let Some((account, access)) = self.candidate(fact, now)? else {
                continue;
            };
            let proxy = match &access.proxy_id {
                None => None,
                Some(id) => {
                    let proxy = match proxies.entry(id.clone()) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                            provider
                                .callbacks
                                .resolve_provider_proxy(id)
                                .await
                                .map_err(resource_error)?,
                        ),
                    };
                    // 已绑定的代理不可用时只排除关联账号，不允许改用默认出口
                    let Some(proxy) = proxy else { continue };
                    Some(proxy.clone())
                }
            };
            if ctx.excludes_proxy(proxy.as_ref()) {
                continue;
            }
            targets.insert(account.id().clone(), access);
            accounts.push(account.with_outbound_proxy(proxy));
        }
        let ids: Vec<_> = accounts
            .iter()
            .map(|account| account.id().clone())
            .collect();
        let (scheduling, cooldowns) = futures::join!(
            provider.leases.load_state(
                ctx.client_api_key_ref(),
                &provider.provider,
                &ids,
                ProviderConcurrencyPool::Shared
            ),
            provider.cooldowns.read_many(&ids),
        );
        let scheduling = scheduling.map_err(store_error)?;
        if cooldowns.len() != accounts.len() {
            return Err(reject(Kind::ProviderInfrastructureUnavailable));
        }
        let mut candidates = Vec::with_capacity(accounts.len());
        for (account, cooldown) in accounts.into_iter().zip(cooldowns) {
            let cooldown = cooldown
                .map_err(store_error)?
                .filter(|cooldown| cooldown.credential_revision() == account.revision());
            let signals = scheduling
                .signals()
                .get(account.id())
                .cloned()
                .ok_or_else(|| reject(Kind::ProviderInfrastructureUnavailable))?
                .with_rate_limit(cooldown.map(|value| value.scheduling_state()));
            candidates.push(AccountCandidate {
                account,
                signals,
                inherited_concurrency: None,
                planned_weekly_reset: None,
            });
        }
        let pinned = self.pinned;
        let cursor = if pinned.is_none() && policy.strategy() == RotationStrategy::RoundRobin {
            Some(
                provider
                    .affinity
                    .round_robin_cursor(&provider.provider, ctx.client_api_key_ref())
                    .await
                    .map_err(store_error)?,
            )
        } else {
            None
        };
        let mut context = AccountSelectionContext::new(policy, ctx.account_eligibility());
        context.now = SystemTime::now();
        context.account_scope = Some(Arc::clone(self.scope));
        context.round_robin_cursor = cursor.unwrap_or_else(|| scheduling.round_robin_cursor());
        context.preferred_account = pinned.cloned();
        context.bound_session_account = bound.cloned();
        context.excluded_accounts = ctx.excluded_accounts().clone();
        if let Some(state) = &affinity {
            state.apply_preference(&mut context);
        }
        let binding_eligible = affinity
            .as_ref()
            .is_some_and(|state| state.binding_eligible(&candidates, &context));
        let follow = affinity
            .as_ref()
            .and_then(|state| {
                state.wait_account(
                    &candidates,
                    &context,
                    pinned.is_none() && scope.queue.max_waiting > 0,
                )
            })
            .cloned();
        Ok(Snapshot {
            candidates,
            context,
            ownership: Ownership {
                pinned: pinned.cloned(),
                bound: bound.cloned(),
                follow,
            },
            state: State {
                targets,
                affinity,
                binding_eligible,
                cursor,
            },
            queued_only: None,
            projected: None,
        })
    }
}
