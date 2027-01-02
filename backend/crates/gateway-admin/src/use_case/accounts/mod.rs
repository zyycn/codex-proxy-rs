//! 统一账号目录与原生 Provider 分派

mod reset_credit_automation;

use self::reset_credit_automation::map_automation_store_error;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use gateway_core::{
    account::{ProviderAccountId, duty::ScheduleDuty},
    engine::probe::{AccountProbe, AccountProbeRequest, AccountProbeTarget},
    routing::{ProviderKind, UpstreamModelId},
    runtime::SnapshotControl,
};

use crate::{
    model::{
        AdminError, MutationContext, Revision,
        account_groups::AccountGroupRef,
        accounts::{
            AccountConnectionTestEvent, AccountConnectionTestEventStream, AccountListQuery,
            AccountPageItem, AccountUpdateResult, AccountUsage, AccountUsageWindowQuery,
            AccountsUpdateResult, BatchUpdateAccounts, UpdateAccount,
        },
        client_keys::ClientKeyBudgetReference,
        observability::TimeRange,
        problem::AccountError,
        provider_credentials::{
            AccountDirectoryItem, AccountDirectoryPage, AccountExportBundle, AccountPersonalInfo,
            AccountRefreshResult, AccountUsageLookback, AccountUsagePeriod,
            ConsumeProviderResetCredit, PrepareCredentialRefresh, ProviderDocument,
            ProviderModelCatalogDocument, ProviderModels, ProviderProfileAvatar, ProviderQuota,
            ProviderQuotaReadRequest, ProviderQuotaRequest, ProviderQuotaWindow,
            ProviderResetCreditResult, ProviderResetCredits, ProviderSubscription,
            QuotaLocalUsageAttribution,
        },
        quota_forecast::{
            AccountQuotaForecastReport, account_quota_forecasts, quota_forecast_source_window,
        },
        quota_forecast::{QuotaForecastPoint, select_forecast_sample},
    },
    ports::{
        provider::{AccountFactsChange, ProviderAdmin, ProviderAdminRegistry},
        store::{AccountListContext, AccountRuntimeStore, AccountStore},
    },
};

use super::{
    commit_credential_refresh, map_provider_error, map_store_error,
    peer_link::upstream::account_capabilities, publish_account_changes, publish_committed,
    validate_prepared_rotation,
};

const CONNECTION_TEST_INPUT: &str = "Reply with exactly OK.";

pub(super) fn validate_native_filter(provider: Option<&ProviderKind>) -> Result<(), AdminError> {
    if provider.is_some_and(ProviderKind::is_plugin) {
        return Err(AccountError::PluginApiRequired.into());
    }
    Ok(())
}

// 即使所选窗口内还没有请求，也需要把统计周期传给账号目录
type SelectedUsage = (Option<AccountUsage>, AccountUsagePeriod);

/// 统一账号页消费的服务
#[async_trait]
pub trait AccountsService: Send + Sync {
    async fn concurrency(
        &self,
        account_id: ProviderAccountId,
        page: u32,
        page_size: u32,
    ) -> Result<crate::model::accounts::AccountConcurrencyPage, AdminError>;

    async fn list(&self, query: AccountListQuery) -> Result<AccountDirectoryPage, AdminError>;

    async fn export(
        &self,
        context: &MutationContext,
        account_ids: Vec<ProviderAccountId>,
    ) -> Result<AccountExportBundle, AdminError>;

    async fn refresh(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError>;

    async fn recover(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError>;

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccount,
    ) -> Result<AccountUpdateResult, AdminError>;

    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateAccounts,
    ) -> Result<AccountsUpdateResult, AdminError>;

    async fn detail(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(AccountDirectoryItem, Option<ProviderDocument>), AdminError>;

    async fn quota(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<AccountDirectoryItem, AdminError>;

    async fn key_budget_references(
        &self,
        account_id: &ProviderAccountId,
        key_groups: &[AccountGroupRef],
    ) -> Result<Vec<ClientKeyBudgetReference>, AdminError>;

    async fn quota_forecast(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountQuotaForecastReport, AdminError>;

    async fn devices(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<crate::model::account_devices::AccountDevices, AdminError> {
        Err(AccountError::DevicesUnsupported.into())
    }

    async fn sign_out_devices(
        &self,
        _context: &MutationContext,
        _account_id: &ProviderAccountId,
        _version: &str,
        _operation: crate::model::account_devices::DeviceSignOut,
    ) -> Result<crate::model::account_devices::DeviceSignOutResult, AdminError> {
        Err(AccountError::DevicesUnsupported.into())
    }

    async fn subscription(
        &self,
        _account_id: &ProviderAccountId,
        _expected_proxy_id: Option<&str>,
    ) -> Result<Option<ProviderSubscription>, AdminError> {
        Err(AccountError::SubscriptionUnsupported.into())
    }

    async fn personal_info(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<AccountPersonalInfo, AdminError> {
        Err(AccountError::ProfileUnsupported.into())
    }

    async fn profile_avatar(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileAvatar, AdminError> {
        Err(AccountError::AvatarUnsupported.into())
    }

    async fn reset_credit_automation_status(
        &self,
        _account_id: ProviderAccountId,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        Err(AccountError::AutoResetUnsupported.into())
    }
    async fn set_reset_credit_automation(
        &self,
        _context: &MutationContext,
        _account_id: ProviderAccountId,
        _enabled: bool,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        Err(AccountError::AutoResetUnsupported.into())
    }
    async fn reconcile_reset_credit_automation(
        &self,
        _account_id: ProviderAccountId,
    ) -> Result<(), AdminError> {
        Err(AccountError::AutoResetUnsupported.into())
    }

    async fn reset_credits(
        &self,
        _context: &MutationContext,
        _account_id: ProviderAccountId,
    ) -> Result<ProviderResetCredits, AdminError> {
        Err(AccountError::QuotaResetUnsupported.into())
    }

    async fn consume_reset_credit(
        &self,
        _context: &MutationContext,
        _command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, AdminError> {
        Err(AccountError::QuotaResetUnsupported.into())
    }

    async fn models(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderModels, AdminError>;

    async fn model_catalog_document(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderModelCatalogDocument, AdminError>;

    async fn test_connection(
        &self,
        target: AccountProbeTarget,
        upstream_model: UpstreamModelId,
    ) -> Result<AccountConnectionTestEventStream, AdminError>;
}

pub(crate) struct DefaultAccountsService {
    accounts: Arc<dyn AccountStore>,
    account_runtime: Arc<dyn AccountRuntimeStore>,
    settings: Arc<dyn crate::ports::store::SettingsStore>,
    timezone: gateway_core::time::DeploymentTimeZone,
    providers: ProviderAdminRegistry,
    published: gateway_core::runtime::RuntimeSnapshotHandle,
    snapshot: Arc<dyn SnapshotControl>,
    probe: Arc<dyn AccountProbe>,
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
}

impl DefaultAccountsService {
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "账号存储、发布、探测与互联分别通过独立端口注入"
    )]
    pub(crate) fn new(
        accounts: Arc<dyn AccountStore>,
        account_runtime: Arc<dyn AccountRuntimeStore>,
        settings: Arc<dyn crate::ports::store::SettingsStore>,
        timezone: gateway_core::time::DeploymentTimeZone,
        providers: ProviderAdminRegistry,
        published: gateway_core::runtime::RuntimeSnapshotHandle,
        snapshot: Arc<dyn SnapshotControl>,
        probe: Arc<dyn AccountProbe>,
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    ) -> Self {
        Self {
            accounts,
            account_runtime,
            settings,
            timezone,
            providers,
            published,
            snapshot,
            probe,
            upstream_info,
        }
    }

    async fn load_rolling_usage(
        &self,
        items: &[AccountPageItem],
        now: DateTime<Utc>,
        quotas: Option<&[ProviderQuota]>,
    ) -> Result<BTreeMap<String, AccountUsage>, AdminError> {
        let mut groups = BTreeMap::<AccountUsageLookback, Vec<String>>::new();
        for (index, item) in items.iter().enumerate() {
            let account = &item.account;
            let provider = self.providers.require(&account.provider_kind).ok();
            let needed_for_quota = provider.as_ref().is_some_and(|provider| {
                provider.needs_rolling_usage_for_quota(&account.authentication_kind)
            });
            // 额度投影前只查 Provider 要求的输入，投影后仅补缺少整号窗口的用量
            if let Some(quotas) = quotas {
                if needed_for_quota
                    || account.authentication_kind == "api_key"
                    || quotas[index].usage_window().is_some()
                {
                    continue;
                }
            } else if !needed_for_quota {
                continue;
            }
            let lookback = provider
                .as_deref()
                .map(ProviderAdmin::account_usage_lookback)
                .unwrap_or_default();
            groups.entry(lookback).or_default().push(account.id.clone());
        }
        let mut usage = BTreeMap::new();
        for (lookback, ids) in groups {
            let range = lookback
                .range(now, self.timezone)
                .map_err(|_| AdminError::internal("时间超出支持范围"))?;
            let rows = if quotas.is_none() {
                self.accounts.load_account_usage(range, &ids).await
            } else {
                self.accounts.load_account_usage_summary(range, &ids).await
            }
            .map_err(|error| map_store_error(error, "local account usage"))?;
            usage.extend(rows.into_iter().map(|row| (row.account_id.clone(), row)));
        }
        Ok(usage)
    }

    async fn read_quotas(
        &self,
        items: &[AccountPageItem],
        rolling_usage: &BTreeMap<String, AccountUsage>,
    ) -> Vec<ProviderQuota> {
        let providers = &self.providers;
        let mut groups = BTreeMap::<_, Vec<usize>>::new();
        for (index, item) in items.iter().enumerate() {
            groups
                .entry(&item.account.provider_kind)
                .or_default()
                .push(index);
        }
        let batches = groups.into_iter().map(|(kind, indices)| async move {
            let provider = match providers.require(kind) {
                Ok(provider) => provider,
                Err(error) => {
                    tracing::warn!(
                        provider = %kind,
                        error = %error,
                        "account directory provider is not registered; showing empty quota"
                    );
                    return Vec::new();
                }
            };
            let requests = indices
                .iter()
                .map(|&index| {
                    let account = &items[index].account;
                    ProviderQuotaReadRequest {
                        account,
                        rolling_usage: rolling_usage.get(&account.id),
                    }
                })
                .collect::<Vec<_>>();
            let results = super::peer_link::upstream::read_quotas(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                &requests,
            )
            .await;
            if results.len() != indices.len() {
                tracing::warn!(
                    provider = %kind,
                    expected = indices.len(),
                    actual = results.len(),
                    "account directory quota batch has invalid length; showing empty quota"
                );
                return Vec::new();
            }
            indices
                .into_iter()
                .zip(results)
                .map(|(index, result)| {
                    let quota = result.unwrap_or_else(|error| {
                        tracing::warn!(
                            account_id = %items[index].account.id,
                            error = %error,
                            "account directory quota projection failed; showing empty quota"
                        );
                        empty_quota()
                    });
                    (index, quota)
                })
                .collect::<Vec<_>>()
        });
        // Provider 可独立完成，回填原页顺序并保留未注册或失败账号的位置
        let mut quotas = vec![empty_quota(); items.len()];
        for (index, quota) in futures::future::join_all(batches)
            .await
            .into_iter()
            .flatten()
        {
            quotas[index] = quota;
        }
        quotas
    }

    async fn load_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountPageItem, AdminError> {
        let runtime = self
            .account_runtime
            .account_runtime(&[account_id.as_str().to_owned()])
            .await
            .map_err(|error| map_store_error(error, "account runtime"))?;
        self.accounts
            .load_account(account_id.as_str(), runtime)
            .await
            .map_err(|error| map_store_error(error, "provider account"))?
            .filter(|item| !item.account.provider_kind.is_plugin())
            .ok_or_else(|| AccountError::NotFound.into())
    }

    async fn provider_for_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(AccountPageItem, Arc<dyn ProviderAdmin>), AdminError> {
        let item = self.load_account(account_id).await?;
        let provider = self
            .providers
            .require(&item.account.provider_kind)
            .map_err(|error| map_provider_error(error, "provider account"))?;
        Ok((item, provider))
    }

    async fn provider_for_outbound(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(AccountPageItem, Arc<dyn ProviderAdmin>), AdminError> {
        let (item, provider) = self.provider_for_account(account_id).await?;
        item.account.ensure_outbound_allowed()?;
        Ok((item, provider))
    }

    async fn attach_quota_local_usage(
        &self,
        accounts: &[AccountPageItem],
        quotas: &mut [ProviderQuota],
    ) -> Result<(), AdminError> {
        let windows = accounts
            .iter()
            .zip(quotas.iter())
            .flat_map(|(item, quota)| {
                quota
                    .windows
                    .iter()
                    .filter(|window| window.local_usage.is_none())
                    .filter_map(|window| quota_usage_window(&item.account.id, window))
            })
            .collect::<Vec<_>>();
        if windows.is_empty() {
            return Ok(());
        }
        let usage_by_window = self
            .accounts
            .load_account_usage_by_windows(&windows)
            .await
            .map_err(|error| map_store_error(error, "quota window usage"))?
            .into_iter()
            .map(|result| ((result.account_id, result.key), result.usage))
            .collect::<BTreeMap<_, _>>();
        for (item, quota) in accounts.iter().zip(quotas) {
            for window in &mut quota.windows {
                if window.local_usage.is_none()
                    && window.local_usage_attribution != QuotaLocalUsageAttribution::Unavailable
                {
                    window.local_usage = usage_by_window
                        .get(&(item.account.id.clone(), window.key.clone()))
                        .cloned();
                }
            }
        }
        Ok(())
    }

    async fn load_api_key_usage(
        &self,
        accounts: &[AccountPageItem],
        quotas: &[ProviderQuota],
    ) -> Result<BTreeMap<String, SelectedUsage>, AdminError> {
        let now = Utc::now();
        let mut usage = BTreeMap::new();
        // 互联账号复用上游最长 Key 窗口，普通 API Key 从账号创建时累计
        let windows = accounts
            .iter()
            .zip(quotas)
            .filter(|(item, _)| item.account.authentication_kind == "api_key")
            .filter_map(|(item, quota)| {
                if quota
                    .upstream
                    .as_ref()
                    .is_some_and(|upstream| upstream.discovered)
                {
                    usage.insert(item.account.id.clone(), quota.upstream_usage());
                    return None;
                }
                usage.insert(item.account.id.clone(), (None, AccountUsagePeriod::General));
                Some(AccountUsageWindowQuery {
                    models: None,
                    account_id: item.account.id.clone(),
                    key: "account-lifetime".to_owned(),
                    range: TimeRange {
                        start: item.account.created_at,
                        end: now,
                    },
                })
            })
            .collect::<Vec<_>>();
        if windows.is_empty() {
            return Ok(usage);
        }
        for result in self
            .accounts
            .load_account_usage_by_windows(&windows)
            .await
            .map_err(|error| map_store_error(error, "API Key account usage"))?
        {
            if let Some((value, _)) = usage.get_mut(&result.account_id) {
                *value = Some(result.usage);
            }
        }
        Ok(usage)
    }

    async fn publish_and_reload_account(
        &self,
        provider: &dyn ProviderAdmin,
        account_id: &ProviderAccountId,
        config_revision: Revision,
    ) -> Result<AccountRefreshResult, AdminError> {
        publish_account_changes(
            self.upstream_info.as_deref(),
            provider,
            self.snapshot.as_ref(),
            config_revision,
            AccountFactsChange::updated(std::slice::from_ref(account_id)),
        )
        .await?;
        Ok(AccountRefreshResult {
            config_revision,
            account: self.load_directory_item(account_id, false).await?,
        })
    }

    async fn load_directory_item(
        &self,
        account_id: &ProviderAccountId,
        refresh_quota: bool,
    ) -> Result<AccountDirectoryItem, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        let account = &stored.account;
        if refresh_quota {
            account.ensure_outbound_allowed()?;
            if !account_capabilities(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                account_id,
                account,
            )
            .quota_refresh
            {
                return Err(AccountError::QuotaRefreshUnsupported.into());
            }
        }
        let now = Utc::now();
        let rolling_usage = self
            .load_rolling_usage(std::slice::from_ref(&stored), now, None)
            .await?
            .remove(&account.id);
        let mut quota = match super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: refresh_quota,
                rolling_usage: rolling_usage.clone(),
            },
        )
        .await
        {
            Ok(quota) => quota,
            // 凭据更新后的账号投影不要求 Provider 提供额度；显式刷新仍须支持该操作
            Err(error)
                if !refresh_quota
                    && error.kind()
                        == crate::ports::provider::ProviderAdminErrorKind::Unsupported =>
            {
                empty_quota()
            }
            Err(error) => return Err(map_provider_error(error, "provider quota")),
        };
        let stored = if refresh_quota {
            self.load_account(account_id).await?
        } else {
            stored
        };
        let items = std::slice::from_ref(&stored);
        self.attach_quota_local_usage(items, std::slice::from_mut(&mut quota))
            .await?;
        let quotas = std::slice::from_ref(&quota);
        let api_key_usage = self
            .load_api_key_usage(items, quotas)
            .await?
            .remove(&stored.account.id);
        let fallback = self
            .load_rolling_usage(items, now, Some(quotas))
            .await?
            .remove(&stored.account.id);
        let usage = resolve_account_usage(
            &quota,
            rolling_usage.or(fallback),
            api_key_usage,
            provider.account_usage_lookback(),
        );
        let schedule_duty = self
            .published
            .snapshot_for_diagnostics()
            .and_then(|snapshot| {
                snapshot.account_schedule_duty(
                    account_id,
                    std::time::SystemTime::now(),
                    quota.shift_usage,
                )
            });
        Ok(self.directory_item(
            account_id,
            stored,
            Some(provider.as_ref()),
            quota,
            usage,
            schedule_duty,
        ))
    }

    fn directory_item(
        &self,
        account_id: &ProviderAccountId,
        mut stored: AccountPageItem,
        provider: Option<&dyn ProviderAdmin>,
        quota: ProviderQuota,
        (usage, usage_period): SelectedUsage,
        schedule_duty: Option<ScheduleDuty>,
    ) -> AccountDirectoryItem {
        let (capabilities, daybreak) = provider
            .map(|provider| {
                (
                    account_capabilities(
                        self.upstream_info.as_deref(),
                        provider,
                        account_id,
                        &stored.account,
                    ),
                    provider.cached_daybreak_tiers(&stored.account),
                )
            })
            .unwrap_or_default();
        AccountDirectoryItem {
            capabilities,
            daybreak,
            schedule_duty,
            model_cooldowns: stored.model_cooldowns,
            platform_icon: stored.platform_icon,
            outbound_proxy_summary: stored.outbound_proxy_summary,
            protection_rules: stored.protection_rules,
            capacity: super::peer_link::upstream::account_capacity(
                &stored.account,
                stored.capacity,
                &quota,
            ),
            plan_type_display: self.providers.resolve_account_plan(
                stored.account.provider_kind.as_str(),
                &mut stored.account.plan_type,
                Some(&quota),
            ),
            projection: stored.projection,
            usage,
            usage_period,
            account: stored.account,
            quota,
        }
    }
}

#[async_trait]
impl AccountsService for DefaultAccountsService {
    async fn concurrency(
        &self,
        account_id: ProviderAccountId,
        page: u32,
        page_size: u32,
    ) -> Result<crate::model::accounts::AccountConcurrencyPage, AdminError> {
        let offset = page
            .checked_sub(1)
            .and_then(|page| page.checked_mul(page_size))
            .filter(|_| (1..=100).contains(&page_size))
            .ok_or(AccountError::ConcurrencyPageInvalid)?;
        if !self
            .accounts
            .account_exists(account_id.as_str())
            .await
            .map_err(|error| map_store_error(error, "account concurrency"))?
        {
            return Err(AccountError::NotFound.into());
        }
        self.account_runtime
            .account_concurrency(account_id.as_str(), u64::from(offset), page_size)
            .await
            .map_err(|error| map_store_error(error, "account concurrency"))
    }

    async fn list(&self, query: AccountListQuery) -> Result<AccountDirectoryPage, AdminError> {
        validate_native_filter(query.provider_kind.as_ref())?;
        let providers = &self.providers;
        let runtime = self
            .account_runtime
            .active_rate_limits()
            .await
            .map_err(|error| map_store_error(error, "account runtime"))?;
        let page = self
            .accounts
            .list_accounts(
                query,
                AccountListContext {
                    runtime,
                    plan_sort: Some(providers),
                },
            )
            .await
            .map_err(|error| map_store_error(error, "account directory"))?;
        let now = Utc::now();
        let ids = page
            .items
            .iter()
            .map(|item| item.account.id.clone())
            .collect::<Vec<_>>();
        // 只读取当前页的租约占用；观测失败不能把账号误报为空闲或拖垮目录
        let in_flight = if ids.is_empty() {
            None
        } else {
            match self.account_runtime.account_in_flight(&ids).await {
                Ok(counts) => counts,
                Err(error) => {
                    tracing::warn!(error = %error, "account capacity projection is unavailable");
                    None
                }
            }
        };
        let mut rolling_usage = self.load_rolling_usage(&page.items, now, None).await?;
        let mut quotas = self.read_quotas(&page.items, &rolling_usage).await;
        self.attach_quota_local_usage(&page.items, &mut quotas)
            .await?;
        rolling_usage.extend(
            self.load_rolling_usage(&page.items, now, Some(&quotas))
                .await?,
        );
        let mut api_key_usage = self.load_api_key_usage(&page.items, &quotas).await?;
        let published = self.published.snapshot_for_diagnostics();
        let mut items = Vec::with_capacity(page.items.len());
        for (mut item, quota) in page.items.into_iter().zip(quotas) {
            let id = ProviderAccountId::new(item.account.id.clone())
                .map_err(|_| AccountError::IdInvalid)?;
            let provider = providers.require(&item.account.provider_kind).ok();
            let lookback = provider
                .as_deref()
                .map(ProviderAdmin::account_usage_lookback)
                .unwrap_or_default();
            let usage = resolve_account_usage(
                &quota,
                rolling_usage.remove(&item.account.id),
                api_key_usage.remove(&item.account.id),
                lookback,
            );
            let schedule_duty = published.as_ref().and_then(|snapshot| {
                snapshot.account_schedule_duty(&id, now.into(), quota.shift_usage)
            });
            item.capacity.used_slots = in_flight
                .as_ref()
                .map(|counts| counts.get(&item.account.id).copied().unwrap_or(0));
            items.push(self.directory_item(
                &id,
                item,
                provider.as_deref(),
                quota,
                usage,
                schedule_duty,
            ));
        }
        Ok(AccountDirectoryPage {
            config_revision: page.config_revision,
            items,
            total: page.total,
            summary: page.summary,
        })
    }

    async fn export(
        &self,
        context: &MutationContext,
        account_ids: Vec<ProviderAccountId>,
    ) -> Result<AccountExportBundle, AdminError> {
        const MAX_EXPORT_ACCOUNTS: usize = 200;
        if !(1..=MAX_EXPORT_ACCOUNTS).contains(&account_ids.len()) {
            return Err(AccountError::ExportCountInvalid {
                limit: MAX_EXPORT_ACCOUNTS,
            }
            .into());
        }
        if account_ids.iter().collect::<BTreeSet<_>>().len() != account_ids.len() {
            return Err(AccountError::ExportDuplicateIds.into());
        }
        let mut scopes = self
            .accounts
            .builtin_account_identities(&account_ids)
            .await
            .map_err(|error| map_store_error(error, "provider account export"))?;
        let mut grouped = BTreeMap::new();
        // 混选时先检查每个账号的导出能力，再读取任何一组明文凭据
        for id in &account_ids {
            let scope = scopes.remove(id.as_str()).ok_or(AccountError::NotFound)?;
            let provider = self
                .providers
                .require(&scope.provider_kind)
                .map_err(|error| map_provider_error(error, "provider account"))?;
            if !provider
                .account_capabilities(id, &scope.authentication_kind)
                .credential_export
            {
                return Err(AccountError::ExportUnsupported.into());
            }
            let (_, accounts) = grouped
                .entry(scope.provider_kind)
                .or_insert_with(|| (provider, Vec::new()));
            accounts.push((id.clone(), scope.authentication_kind));
        }
        let mut documents = Vec::with_capacity(grouped.len());
        for (provider_kind, (provider, accounts)) in grouped {
            let credentials = self
                .accounts
                .load_credentials_for_export(&provider_kind, &accounts)
                .await
                .map_err(|error| map_store_error(error, "provider account export"))?;
            documents.push(
                provider
                    .export_credentials(credentials)
                    .await
                    .map_err(|error| map_provider_error(error, "provider account export"))?,
            );
        }
        self.accounts
            .record_credential_export(&account_ids, context)
            .await
            .map_err(|error| map_store_error(error, "provider account export audit"))?;
        Ok(AccountExportBundle {
            exported_at: Utc::now(),
            documents,
        })
    }

    async fn refresh(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError> {
        let (stored, provider) = self.provider_for_outbound(&account_id).await?;
        let account = stored.account;
        let prepared = provider
            .prepare_refresh(PrepareCredentialRefresh {
                account: account.clone(),
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential refresh"))?;
        validate_prepared_rotation(&account, &prepared, "provider credential refresh")?;
        let result = commit_credential_refresh(
            self.accounts.as_ref(),
            prepared,
            context,
            "provider credential refresh",
        )
        .await?;
        self.publish_and_reload_account(
            provider.as_ref(),
            &result.account_id,
            result.config_revision,
        )
        .await
    }

    async fn recover(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError> {
        let (stored, provider) = self.provider_for_account(&account_id).await?;
        let config_revision = if stored.account.enabled {
            self.accounts
                .recover_account(&account_id, context)
                .await
                .map_err(|error| map_store_error(error, "provider account recovery"))?
                .config_revision
        } else {
            // 停用只表示不参与调度，重新启用不能抹除已观测的额度、凭据或冷却事实
            self.accounts
                .batch_update_accounts(
                    BatchUpdateAccounts {
                        quota_settings: None,
                        auto_use_quota_credits: None,
                        account_ids: vec![account_id.to_string()],
                        enabled: Some(true),
                        concurrency_limit: None,
                        rpm_limit: None,
                        weight: None,
                        model_access: None,
                        group_ids: None,
                        outbound_proxy: None,
                    },
                    Default::default(),
                    context,
                )
                .await
                .map_err(|error| map_store_error(error, "enable provider account"))?
                .config_revision
        };
        self.publish_and_reload_account(provider.as_ref(), &account_id, config_revision)
            .await
    }

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccount,
    ) -> Result<AccountUpdateResult, AdminError> {
        let account_id = ProviderAccountId::new(command.account_id.clone())
            .map_err(|_| AccountError::IdInvalid)?;
        let (_, provider) = self.provider_for_account(&account_id).await?;
        let enabled = command.enabled;
        let result = self
            .accounts
            .update_account(command, context)
            .await
            .map_err(|error| map_store_error(error, "provider account"))?;
        if !enabled {
            super::notify_account_unavailable(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                &account_id,
            )
            .await;
        }
        publish_account_changes(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            self.snapshot.as_ref(),
            result.config_revision,
            AccountFactsChange::updated(std::slice::from_ref(&account_id)),
        )
        .await?;
        Ok(result)
    }

    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateAccounts,
    ) -> Result<AccountsUpdateResult, AdminError> {
        let account_ids = command
            .account_ids
            .iter()
            .map(|id| ProviderAccountId::new(id.clone()).map_err(|_| AccountError::IdInvalid))
            .collect::<Result<Vec<_>, _>>()?;
        let mut providers = BTreeMap::<
            ProviderKind,
            (
                Arc<dyn ProviderAdmin>,
                Vec<ProviderAccountId>,
                Vec<ProviderAccountId>,
            ),
        >::new();
        let mut pauses = BTreeMap::new();
        // 未修改额度时只需按平台分派提交后的通知，批量读取归属即可
        let scopes = if command.quota_settings.is_none() && command.auto_use_quota_credits.is_none()
        {
            Some(
                self.accounts
                    .builtin_account_identities(&account_ids)
                    .await
                    .map_err(|error| map_store_error(error, "provider accounts"))?,
            )
        } else {
            None
        };
        for account_id in &account_ids {
            if let Some(scopes) = &scopes {
                let scope = scopes
                    .get(account_id.as_str())
                    .ok_or(AccountError::NotFound)?;
                let provider = self
                    .providers
                    .require(&scope.provider_kind)
                    .map_err(|error| map_provider_error(error, "provider account"))?;
                let (_, selected, _) = providers
                    .entry(scope.provider_kind.clone())
                    .or_insert_with(|| (provider, Vec::new(), Vec::new()));
                selected.push(account_id.clone());
                continue;
            }
            let (mut item, provider) = self.provider_for_account(account_id).await?;
            if let Some(settings) = &command.quota_settings {
                if !provider
                    .account_capabilities(account_id, &item.account.authentication_kind)
                    .quota_settings_supported
                {
                    return Err(AccountError::QuotaSettingsUnsupported.into());
                }
                let previous_settings = item.account.quota_settings.clone();
                let settings = settings.clone();
                let mut observed_at = None;
                let mut paused = false;
                if !settings.is_empty() {
                    item.account.quota_settings = settings.clone();
                    let quota = provider
                        .read_quotas(&[ProviderQuotaReadRequest {
                            account: &item.account,
                            rolling_usage: None,
                        }])
                        .await
                        .into_iter()
                        .next()
                        .ok_or(AccountError::QuotaObservationMissing)?
                        .map_err(|error| map_provider_error(error, "provider quota"))?;
                    for (key, setting) in settings.iter() {
                        // 已消失或无法再归组的桶可原样保留，禁止写入未经观测的新配置
                        if previous_settings.get(key) == Some(setting) {
                            continue;
                        }
                        let window = quota
                            .windows
                            .iter()
                            .find(|window| window.key == key)
                            .ok_or(AccountError::QuotaBucketUnobserved)?;
                        match &window.local_usage_attribution {
                            QuotaLocalUsageAttribution::AccountWide => {}
                            QuotaLocalUsageAttribution::Models(group) if !group.ids.is_empty() => {
                                if setting
                                    .warmup
                                    .as_ref()
                                    .is_some_and(|warmup| !group.ids.contains(&warmup.model))
                                {
                                    return Err(AccountError::QuotaBucketModelMismatch.into());
                                }
                            }
                            _ => return Err(AccountError::QuotaBucketNotGeneral.into()),
                        }
                    }
                    observed_at = quota.observed_at;
                    paused = !quota.paused_windows.is_empty();
                }
                pauses.insert(
                    item.account.id.clone(),
                    crate::model::accounts::PreparedQuotaPause {
                        settings,
                        previous_settings,
                        revision: item.account.credential_revision,
                        observed_at,
                        access_observed_at: item.account.quota.observed_at().map(Into::into),
                        paused,
                    },
                );
            }
            if command.auto_use_quota_credits.is_some()
                && !provider
                    .account_capabilities(account_id, &item.account.authentication_kind)
                    .quota_credits
            {
                return Err(AccountError::CreditsUnsupported.into());
            }
            let (_, selected, exhausted) = providers
                .entry(item.account.provider_kind)
                .or_insert_with(|| (provider, Vec::new(), Vec::new()));
            selected.push(account_id.clone());
            if command.auto_use_quota_credits == Some(true)
                && !item.account.auto_use_quota_credits
                && item.account.quota.is_exhausted()
            {
                exhausted.push(account_id.clone());
            }
        }
        let enabled = command.enabled;
        let result = self
            .accounts
            .batch_update_accounts(command, pauses, context)
            .await
            .map_err(|error| map_store_error(error, "provider accounts"))?;
        for (provider, provider_ids, _) in providers.values() {
            if enabled == Some(false) {
                for account_id in provider_ids {
                    super::notify_account_unavailable(
                        self.upstream_info.as_deref(),
                        provider.as_ref(),
                        account_id,
                    )
                    .await;
                }
            }
            super::notify_account_facts_changed(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                AccountFactsChange::updated(provider_ids),
            )
            .await;
        }
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        for (provider, _, exhausted) in providers.into_values() {
            if exhausted.is_empty() {
                continue;
            }
            super::credential_mutation::observe_account_quotas(
                self.upstream_info.as_ref(),
                &provider,
                &self.accounts,
                AccountFactsChange::updated(&exhausted),
                context.request_id.as_str(),
            );
        }
        Ok(result)
    }

    async fn detail(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(AccountDirectoryItem, Option<ProviderDocument>), AdminError> {
        let item = self.load_directory_item(account_id, false).await?;
        let configuration = self
            .providers
            .require(&item.account.provider_kind)
            .map_err(|error| map_provider_error(error, "provider account"))?
            .account_configuration(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider account configuration"))?;
        Ok((item, configuration))
    }

    async fn quota(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<AccountDirectoryItem, AdminError> {
        self.load_directory_item(account_id, refresh).await
    }

    async fn key_budget_references(
        &self,
        account_id: &ProviderAccountId,
        key_groups: &[AccountGroupRef],
    ) -> Result<Vec<ClientKeyBudgetReference>, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        if !key_groups.is_empty()
            && !stored.account.groups.iter().any(|account_group| {
                account_group.enabled && key_groups.iter().any(|group| group.id == account_group.id)
            })
        {
            return Err(AccountError::ReferenceOutOfScope.into());
        }
        // 只取已观测的额度边界，预览与确认都不触发上游刷新或账号用量聚合
        let quota = match super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            &stored.account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: false,
                rolling_usage: None,
            },
        )
        .await
        {
            Ok(quota) => quota,
            Err(error)
                if error.kind() == crate::ports::provider::ProviderAdminErrorKind::Unsupported =>
            {
                return Ok(Vec::new());
            }
            Err(error) => return Err(map_provider_error(error, "provider quota")),
        };
        let now = Utc::now();
        Ok(quota
            .windows
            .into_iter()
            .filter_map(|window| ClientKeyBudgetReference::from_current_window(window, now))
            .collect())
    }

    async fn quota_forecast(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountQuotaForecastReport, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        if !provider
            .account_capabilities(account_id, &stored.account.authentication_kind)
            .quota_forecast
        {
            return Err(AccountError::QuotaForecastUnsupported.into());
        }
        let quota = super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            &stored.account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: false,
                rolling_usage: None,
            },
        )
        .await
        .map_err(|error| map_provider_error(error, "forecast quota snapshot"))?;
        let now = Utc::now();
        let mut samples = Vec::new();
        let mut selected_keys = BTreeSet::new();
        for period in [AccountUsagePeriod::Weekly, AccountUsagePeriod::Monthly] {
            let Some((window, _)) = quota_forecast_source_window(&quota, period) else {
                continue;
            };
            // 缺少一个周期时两个结果会复用同一窗口，只查询一次历史快照
            if !selected_keys.insert(window.key.as_str()) {
                continue;
            }
            let (Some(mut query), Some(observed), Some(percent)) = (
                quota_usage_window(account_id.as_str(), window),
                quota.observed_at,
                window.used_percent,
            ) else {
                continue;
            };
            let reset_at = query.range.end;
            let window_duration = reset_at - query.range.start;
            query.range.start = query.range.start.max(stored.account.created_at);
            if query.range.start >= observed
                || observed > now
                || now >= query.range.end
                || !percent.is_finite()
                || !(0.0..=100.0).contains(&percent)
            {
                continue;
            }
            query.range.end = observed;
            let history = self
                .accounts
                .load_quota_forecast_history(&query)
                .await
                .map_err(|error| map_store_error(error, "forecast paired usage"))?;
            let mut points = Vec::new();
            let mut plan_changed = false;
            for point in history.points {
                let Some(fact) =
                    provider.quota_forecast_observation(&point.provider_observation, window)
                else {
                    continue;
                };
                let (Some(current_plan), Some(previous_plan)) =
                    (quota.plan_type.as_deref(), fact.plan_type.as_deref())
                else {
                    continue;
                };
                let Some(start) = fact.reset_at.checked_sub_signed(window_duration) else {
                    continue;
                };
                if point.completed_at >= observed
                    || point.started_at < query.range.start
                    || point.completed_at < start
                    || point.completed_at >= fact.reset_at
                {
                    continue;
                }
                if !current_plan.eq_ignore_ascii_case(previous_plan) {
                    points.clear();
                    plan_changed = true;
                    continue;
                }
                points.push(QuotaForecastPoint {
                    started_at: point.started_at,
                    observed_at: point.completed_at,
                    reset_at: fact.reset_at,
                    used_percent: fact.used_percent,
                    usage: point.usage,
                });
            }
            let sample = select_forecast_sample(
                window.key.clone(),
                query.range.start,
                QuotaForecastPoint {
                    started_at: observed,
                    observed_at: observed,
                    reset_at,
                    used_percent: percent,
                    usage: history.usage,
                },
                points,
                history.pending_request_count,
                plan_changed,
            );
            samples.push(sample);
        }
        Ok(AccountQuotaForecastReport {
            account_id: account_id.to_string(),
            generated_at: now,
            forecasts: account_quota_forecasts(&quota, stored.account.created_at, now, &samples),
        })
    }

    async fn devices(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<crate::model::account_devices::AccountDevices, AdminError> {
        let (_, provider) = self.provider_for_outbound(account_id).await?;
        provider
            .devices(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider devices"))
    }

    async fn sign_out_devices(
        &self,
        _context: &MutationContext,
        account_id: &ProviderAccountId,
        version: &str,
        operation: crate::model::account_devices::DeviceSignOut,
    ) -> Result<crate::model::account_devices::DeviceSignOutResult, AdminError> {
        let (_, provider) = self.provider_for_outbound(account_id).await?;
        provider
            .sign_out_devices(account_id, version, operation)
            .await
            .map_err(|error| map_provider_error(error, "provider device sign out"))
    }

    async fn subscription(
        &self,
        account_id: &ProviderAccountId,
        expected_proxy_id: Option<&str>,
    ) -> Result<Option<ProviderSubscription>, AdminError> {
        let (item, provider) = self.provider_for_outbound(account_id).await?;
        let account = &item.account;
        // 预期代理只约束当前绑定，调用方不能借此指定新的出口
        let expected_proxy = match (expected_proxy_id, account.outbound_proxy.as_ref()) {
            (None, _) => None,
            (Some(id), Some(proxy))
                if account.outbound_proxy_enabled
                    && account.outbound_proxy_id.as_deref() == Some(id) =>
            {
                Some(proxy)
            }
            _ => return Err(AccountError::ProxyBindingUnavailable.into()),
        };
        provider
            .subscription(account, expected_proxy)
            .await
            .map_err(|error| map_provider_error(error, "provider subscription"))
    }

    async fn personal_info(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountPersonalInfo, AdminError> {
        let (initial, provider) = self.provider_for_outbound(account_id).await?;
        // 两项读取相互独立；不因其中一项失败而取消另一项，也不触发凭据或额度刷新
        let (profile, subscription) = futures::join!(
            provider.profile_statistics(account_id),
            provider.subscription(&initial.account, None),
        );
        let profile =
            profile.map_err(|error| map_provider_error(error, "provider profile statistics"));
        let subscription = subscription
            .map_err(|error| map_provider_error(error, "provider subscription"))
            .ok()
            .flatten()
            .filter(|value| value.expires_at.is_some());

        // 汇聚等待期间发生重新授权、换绑或删除时，不返回混合身份的数据
        let current = self.load_account(account_id).await?;
        if current.account.provider_kind != initial.account.provider_kind
            || current.account.credential_revision != initial.account.credential_revision
            || current.account.upstream_user_id != initial.account.upstream_user_id
            || current.account.upstream_account_id != initial.account.upstream_account_id
        {
            return Err(AccountError::IdentityChanged.into());
        }
        Ok(AccountPersonalInfo {
            profile,
            subscription,
        })
    }

    async fn profile_avatar(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileAvatar, AdminError> {
        let (_, provider) = self.provider_for_outbound(account_id).await?;
        provider
            .profile_avatar(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider profile avatar"))
    }

    async fn reset_credit_automation_status(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        self.automation_status(&account_id).await
    }
    async fn set_reset_credit_automation(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
        enabled: bool,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        self.configure_automation(context, &account_id, enabled)
            .await
    }
    async fn reconcile_reset_credit_automation(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<(), AdminError> {
        self.reconcile_automation(&account_id).await
    }

    async fn reset_credits(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<ProviderResetCredits, AdminError> {
        // 查卡本身不要求独占，未取得操作权时不能用这次观测覆盖正在变化的计划
        let guard = self.try_reset_credit_lock(&account_id).await;
        let credits = self
            .reset_credits_upstream(context, account_id.clone())
            .await?;
        let update = async {
            let Some(mut guard) = guard? else {
                return Ok(());
            };
            guard.check().await.map_err(map_automation_store_error)?;
            self.remember_reset_credits(&account_id, &credits).await
        };
        if let Err(error) = update.await {
            tracing::warn!(
                account_id = account_id.as_str(),
                error_kind = error.kind().as_str(),
                "保存重置卡计划失败"
            );
        }
        Ok(credits)
    }

    async fn consume_reset_credit(
        &self,
        context: &MutationContext,
        command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, AdminError> {
        let mut guard = self.reset_credit_lock(&command.account_id).await?;
        let automation = self
            .accounts
            .reset_credit_automation(command.account_id.as_str())
            .await
            .map_err(map_automation_store_error)?;
        if automation.as_ref().is_some_and(|record| {
            record
                .state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.credit.expires_at > Utc::now())
        }) {
            return Err(AccountError::AutoResetPending.into());
        }
        let account_id = command.account_id.clone();
        let requested_credit = command.credit_id.clone();
        let result = self
            .consume_reset_credit_upstream(context, command, guard.as_mut())
            .await?;
        // 停用会保留用卡计划，仍需移除已确认消费的卡片
        if matches!(result.code.as_str(), "reset" | "already_redeemed")
            && let Err(error) = self
                .forget_redeemed_credit(
                    &account_id,
                    result
                        .credit
                        .as_ref()
                        .map(|credit| credit.id.as_str())
                        .or(requested_credit.as_deref()),
                )
                .await
        {
            tracing::warn!(
                account_id = account_id.as_str(),
                error_kind = error.kind().as_str(),
                "更新已使用的重置卡计划失败"
            );
        }
        Ok(result)
    }

    async fn models(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderModels, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        if refresh {
            stored.account.ensure_outbound_allowed()?;
        }
        provider
            .models(account_id, refresh)
            .await
            .map_err(|error| map_provider_error(error, "provider model catalog"))
    }

    async fn model_catalog_document(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderModelCatalogDocument, AdminError> {
        let (_, provider) = self.provider_for_account(account_id).await?;
        provider
            .model_catalog_document(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider model catalog document"))
    }

    async fn test_connection(
        &self,
        target: AccountProbeTarget,
        upstream_model: UpstreamModelId,
    ) -> Result<AccountConnectionTestEventStream, AdminError> {
        let (stored, provider) = self.provider_for_outbound(target.account_id()).await?;
        let account = stored.account;
        let model = upstream_model.as_str().to_owned();
        let operation = provider
            .connection_test_operation(&upstream_model, CONNECTION_TEST_INPUT)
            .await
            .map_err(|error| map_provider_error(error, "provider connection test"))?;
        let initial = vec![
            AccountConnectionTestEvent::Started {
                model: model.clone(),
            },
            AccountConnectionTestEvent::Request {
                model,
                input_text: CONNECTION_TEST_INPUT.to_owned(),
                stream: true,
                store: false,
            },
        ];
        let probe = Arc::clone(&self.probe);
        let terminal = futures::stream::once(async move {
            let result = probe
                .probe(
                    AccountProbeRequest {
                        target,
                        provider_kind: account.provider_kind,
                        upstream_model,
                        operation,
                    },
                    None,
                )
                .await;
            match result {
                Ok(result) => result
                    .text
                    .into_iter()
                    .map(|text| AccountConnectionTestEvent::Content { text })
                    .chain(std::iter::once(AccountConnectionTestEvent::Completed))
                    .collect(),
                Err(error) => {
                    let upstream_status = error
                        .upstream_response()
                        .map(gateway_core::engine::probe::AccountProbeUpstreamResponse::status);
                    let upstream_content_type = error
                        .upstream_response()
                        .and_then(|response| response.content_type())
                        .and_then(|value| std::str::from_utf8(value).ok())
                        .map(ToOwned::to_owned);
                    let upstream_body = error
                        .upstream_response()
                        .and_then(gateway_core::engine::probe::AccountProbeUpstreamResponse::body)
                        .map(|body| String::from_utf8_lossy(body).into_owned());
                    let message = error.client_message().to_owned();
                    vec![AccountConnectionTestEvent::Failed {
                        source: error.source(),
                        gateway_error_code: error.kind(),
                        proxy_hint: error.proxy_hint(),
                        send_state: error.send_state(),
                        message,
                        provider_error_code: error.client_error_code().map(ToOwned::to_owned),
                        provider_error_type: error.client_error_type().map(ToOwned::to_owned),
                        upstream_status,
                        upstream_content_type,
                        upstream_body,
                    }]
                }
            }
        })
        .flat_map(futures::stream::iter);
        Ok(Box::pin(futures::stream::iter(initial).chain(terminal)))
    }
}

fn resolve_account_usage(
    quota: &ProviderQuota,
    rolling_usage: Option<AccountUsage>,
    api_key_usage: Option<SelectedUsage>,
    lookback: AccountUsageLookback,
) -> SelectedUsage {
    if let Some(usage) = api_key_usage {
        return usage;
    }
    if let Some((window, period)) = quota.usage_window() {
        return (window.local_usage.clone(), period);
    }
    // 模型分组额度无法归属整号用量，本地统计独立回退，不能为此合成上游额度桶
    (rolling_usage, lookback.period())
}

fn map_reset_credits_error_after_refresh(
    error: crate::ports::provider::ProviderAdminError,
) -> AdminError {
    if error.kind() == crate::ports::provider::ProviderAdminErrorKind::CredentialRefreshRequired {
        return AccountError::RefreshedCredentialRejected.into();
    }
    map_provider_error(error, "provider reset credits")
}

/// 账号目录中单个账号 quota 读取失败时使用的空额度投影
fn empty_quota() -> ProviderQuota {
    ProviderQuota::default()
}

fn quota_usage_window(
    account_id: &str,
    window: &ProviderQuotaWindow,
) -> Option<AccountUsageWindowQuery> {
    let (mut start, reset_at) = window.observed_bounds()?;
    let models = match &window.local_usage_attribution {
        QuotaLocalUsageAttribution::AccountWide => None,
        QuotaLocalUsageAttribution::Models(group) => {
            if reset_at <= Utc::now() {
                return None;
            }
            if let Some(since) = group.usage_since {
                start = start.max(since);
            }
            Some(group.ids.clone())
        }
        QuotaLocalUsageAttribution::Unavailable => return None,
    };
    let range = TimeRange::new(start, reset_at).ok()?;
    // 上游百分比以该 reset 边界定义；以当前时间回推会让本地 Token 属于另一窗口
    Some(AccountUsageWindowQuery {
        models,
        account_id: account_id.to_owned(),
        key: window.key.clone(),
        range,
    })
}
