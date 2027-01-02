//! AGY 额度刷新、持久观测与选号投影，凭据版本和观察时间由 Store 隔离

use super::document::Document;
use crate::{
    credential::catalog::CatalogService,
    credential::{Authentication, CredentialService, oauth::error},
};
use futures::{StreamExt, stream};
use gateway_admin::model::problem::ProviderError;
use gateway_admin::{
    model::provider_credentials::ProviderQuota,
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind},
};
use gateway_core::{
    account::{
        AccountQuotaSignals, OpaqueProviderData, ProviderAccount, ProviderAccountId,
        ProviderAccountStore, QuotaMergeBase, QuotaObservation, QuotaObservationVersion,
        QuotaWriteOutcome,
    },
    lifecycle::CancellationToken,
    provider_ports::{ProviderLeaseAcquisition, ProviderLeaseRequest, ProviderRefreshLeaseRequest},
    routing::ProviderKind,
    task::{ScheduledTask, WorkerCycleContext, WorkerTaskError},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

enum Observation<'a> {
    Full(&'a Document),
    Rejected { model: &'a str, until: SystemTime },
    SuccessfulProbe(&'a str),
    Credit(&'a crate::transport::account::Credit),
}

pub(crate) struct CandidateQuota {
    pub(crate) exhausted: bool,
    pub(crate) signals: Option<AccountQuotaSignals>,
    pub(crate) plan_type: Option<String>,
    pub(crate) plan_display: Option<String>,
}

struct WindowRefresh {
    version: QuotaObservationVersion,
    due_at: Option<SystemTime>,
    sampled_at: SystemTime,
}

impl WindowRefresh {
    fn is_due(&self, now: SystemTime) -> bool {
        self.due_at.is_some_and(|at| at <= now)
    }
}

struct RetryState {
    revision: gateway_core::account::CredentialRevision,
    proxy: Option<gateway_core::account::OutboundProxy>,
    failures: u32,
    observed_at: SystemTime,
    after: tokio::time::Instant,
    error: ProviderAdminError,
}

pub(crate) struct QuotaService {
    kind: ProviderKind,
    pub(super) accounts: Arc<dyn ProviderAccountStore>,
    credentials: Arc<CredentialService>,
    catalog: Arc<CatalogService>,
    origin: url::Url,
    cursor: AtomicUsize,
    queries: super::super::query::Queries<()>,
    retries: std::sync::Mutex<BTreeMap<ProviderAccountId, RetryState>>,
    window_refreshes: tokio::sync::Mutex<BTreeMap<ProviderAccountId, WindowRefresh>>,
}

impl QuotaService {
    pub(crate) async fn peer_model_facts(
        &self,
        accounts: &[gateway_admin::model::accounts::AccountRecord],
    ) -> Result<
        BTreeMap<String, gateway_admin::ports::provider::ProviderPeerAccountModels>,
        ProviderAdminError,
    > {
        let authorized: BTreeMap<_, _> = accounts
            .iter()
            .filter(|a| {
                a.provider_kind == self.kind
                    && Authentication::is_direct_account_kind(&a.authentication_kind)
            })
            .map(|a| (a.id.as_str(), a))
            .collect();
        let ids = authorized
            .keys()
            .map(|id| ProviderAccountId::new(*id).map_err(|_| error(Kind::Invalid)))
            .collect::<Result<Vec<_>, _>>()?;
        let quotas: BTreeMap<_, _> = self
            .accounts
            .get_quotas(&ids)
            .await
            .map_err(unavailable)?
            .into_iter()
            .map(|q| (q.account_id.clone(), q))
            .collect();
        let catalogs = self
            .catalog
            .catalogs()
            .await
            .map_err(|e| error(Kind::Unavailable).with_source(e))?;
        let mut facts = BTreeMap::new();
        let now = SystemTime::now();
        for (owners, catalog) in catalogs {
            for owner in owners {
                let Some(account) = authorized
                    .get(owner.account_id.as_str())
                    .filter(|a| a.credential_revision.get() == owner.revision.get())
                else {
                    continue;
                };
                let observation = quotas
                    .get(&owner.account_id)
                    .filter(|q| q.expected_revision == owner.revision);
                let document = observation.map(parse).transpose()?;
                let models = catalog
                    .models
                    .keys()
                    .map(|model| {
                        let quota = observation.zip(document.as_ref()).and_then(|(o, d)| {
                            if let Some(until) = d.limit_until(model, &account.quota_settings, now)
                            {
                                return Some(
                                    gateway_admin::ports::provider::ProviderPeerModelQuota {
                                        state: gateway_core::account::QuotaState::exhausted(
                                            gateway_core::account::QuotaEvidence::UsageLimitReached,
                                            o.observed_at,
                                            Some(until),
                                        ),
                                        valid_until: until,
                                    },
                                );
                            }
                            d.model_observation(
                                model,
                                account.auto_use_quota_credits,
                                o.observed_at,
                                now,
                            )
                        });
                        (model.clone(), quota)
                    })
                    .collect();
                facts.insert(
                    owner.account_id.as_str().to_owned(),
                    gateway_admin::ports::provider::ProviderPeerAccountModels {
                        credential_revision: owner.revision,
                        models,
                    },
                );
            }
        }
        Ok(facts)
    }
    pub(crate) fn new(
        kind: ProviderKind,
        accounts: Arc<dyn ProviderAccountStore>,
        credentials: Arc<CredentialService>,
        catalog: Arc<CatalogService>,
        origin: url::Url,
    ) -> Self {
        Self {
            kind,
            accounts,
            credentials,
            catalog,
            origin,
            cursor: AtomicUsize::new(0),
            queries: Default::default(),
            retries: Default::default(),
            window_refreshes: Default::default(),
        }
    }

    pub(crate) async fn read(
        &self,
        id: &ProviderAccountId,
    ) -> Result<ProviderQuota, ProviderAdminError> {
        let account = self
            .accounts
            .get_account(id)
            .await
            .map_err(unavailable)?
            .filter(|a| a.provider() == &self.kind)
            .ok_or_else(|| error(Kind::NotFound))?;
        if account.authentication_kind() == super::super::api_key::API_KEY {
            return Ok(ProviderQuota::default());
        }
        let observations = self
            .accounts
            .get_quotas(std::slice::from_ref(id))
            .await
            .map_err(unavailable)?;
        if let Some(observation) = observations
            .into_iter()
            .find(|o| &o.account_id == id && o.expected_revision == account.revision())
        {
            let doc = parse(&observation)?;
            return Ok(doc.project(observation.observed_at));
        }
        Ok(ProviderQuota::default())
    }

    pub(crate) async fn refresh(&self, id: &ProviderAccountId) -> Result<(), ProviderAdminError> {
        let current = self.credentials.current(id).await?;
        if current.account.authentication_kind() != "oauth" {
            return Err(error(Kind::Unsupported));
        }
        let profile = self.credentials.request_profile().await?;
        self.queries
            .run(
                super::super::query::QueryIdentity::new(&current.account, &profile),
                async {
                    if let Some(error) = self.retry_error(&current.account) {
                        return Err(error);
                    }
                    let request = ProviderLeaseRequest::Refresh(
                        ProviderRefreshLeaseRequest::quota(&current.account),
                    );
                    let ProviderLeaseAcquisition::Acquired(_lease) = self
                        .credentials
                        .leases
                        .try_acquire(request)
                        .await
                        .map_err(|e| error(Kind::Unavailable).with_source(e))?
                    else {
                        return Err(error(Kind::Conflict));
                    };
                    let refreshed = self.credentials.current(id).await?;
                    if refreshed.account.revision() != current.account.revision()
                        || refreshed.account.outbound_proxy() != current.account.outbound_proxy()
                    {
                        return Err(error(Kind::Conflict));
                    }
                    self.refresh_current(&refreshed, &profile).await
                },
            )
            .await
    }

    fn retry_error(&self, account: &ProviderAccount) -> Option<ProviderAdminError> {
        self.retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account.id())
            .filter(|retry| {
                retry.revision == account.revision()
                    && retry.proxy.as_ref() == account.outbound_proxy()
                    && retry.after > tokio::time::Instant::now()
            })
            .map(|retry| retry.error.clone())
    }

    async fn refresh_current(
        &self,
        current: &gateway_core::account::LoadedCredential,
        profile: &crate::profile::ClientProfile,
    ) -> Result<(), ProviderAdminError> {
        let material = self
            .credentials
            .material(current)
            .map_err(|e| error(Kind::CredentialRefreshRequired).with_source(e))?;
        let client = self
            .credentials
            .clients
            .client(
                self.accounts.outbound_policy(),
                &self.origin,
                &current.account,
                profile,
                &[],
            )
            .map_err(upstream)?;
        let observed_at = SystemTime::now();
        let token = &material.access_token;
        let discovery = self
            .upstream_result(
                &current.account,
                observed_at,
                client.discover(token, true).await,
            )
            .await?;
        let route = discovery.route;
        let (doc, fetched) = if let Some(project) = route.project() {
            // Cloud Code 的逐模型额度随目录返回，持久目录已剥离这些短期值
            let (fetched, summary) = tokio::join!(
                client.catalog(token, &route),
                client.cloud.quota_summary(token, project)
            );
            // 项目目录也属于额度查询，限流或解析失败须遵守同一账号的退避
            let catalog = self
                .upstream_result(&current.account, observed_at, fetched)
                .await?;
            let result = summary.and_then(|summary| {
                Document::from_cloud(discovery.plan, &catalog, summary).map_err(|e| {
                    crate::transport::sent(gateway_core::error::ProviderErrorKind::Protocol)
                        .with_source(e)
                })
            });
            let doc = self
                .upstream_result(&current.account, observed_at, result)
                .await;
            (doc, Some(catalog))
        } else {
            // AICode 提供独立额度桶，目录只在缺失、过期或套餐变化后重查
            let info = self
                .upstream_result(
                    &current.account,
                    observed_at,
                    client.aicode.license(token).await,
                )
                .await?;
            let previous = self
                .accounts
                .get_quotas(std::slice::from_ref(current.account.id()))
                .await
                .map_err(unavailable)?;
            let confirmed = previous.iter().any(|quota| {
                quota.expected_revision == current.account.revision()
                    && quota.plan_type.as_deref() == Some(info.user_tier.as_str())
            });
            let cached = if confirmed {
                self.catalog
                    .fresh(&current.account, &info.user_tier)
                    .await?
            } else {
                None
            };
            let (fetched, summary) = tokio::join!(
                async {
                    if cached.is_none() {
                        Some(client.catalog(token, &route).await)
                    } else {
                        None
                    }
                },
                client.aicode.quota(token)
            );
            let summary = self
                .upstream_result(&current.account, observed_at, summary)
                .await;
            let fetched = match fetched {
                Some(Ok(catalog)) => Some(catalog),
                Some(Err(failure)) => {
                    // 体验目录失败仍可使用独立的额度桶，目录由后台任务恢复
                    super::super::record_account_failure(
                        self.accounts.as_ref(),
                        &current.account,
                        &failure,
                    )
                    .await;
                    tracing::warn!(account_id = %current.account.id(), error_kind = ?failure.kind(), "Antigravity 模型目录刷新失败");
                    None
                }
                None => None,
            };
            let empty = crate::transport::Catalog {
                route: Default::default(),
                models: Default::default(),
                metadata: Default::default(),
            };
            let catalog = cached.as_deref().or(fetched.as_ref()).unwrap_or(&empty);
            let doc = summary.map(|summary| Document::from_upstream(info, catalog, summary));
            (doc, fetched)
        };
        let doc = match doc {
            Ok(doc) => doc,
            Err(failure) => {
                if let Some(catalog) = fetched {
                    let _ = self
                        .catalog
                        .publish(
                            &current.account,
                            current.account.plan_type().map(str::to_owned),
                            catalog,
                            observed_at,
                        )
                        .await;
                }
                return Err(failure);
            }
        };
        let plan = doc.plan_type();
        self.merge_observation(&current.account, observed_at, Observation::Full(&doc))
            .await?;
        {
            let mut retries = self
                .retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retries.get(current.account.id()).is_some_and(|retry| {
                retry.revision == current.account.revision()
                    && retry.proxy.as_ref() == current.account.outbound_proxy()
                    && retry.observed_at <= observed_at
            }) {
                retries.remove(current.account.id());
            }
        }
        if let Some(catalog) = fetched {
            self.catalog
                .publish(&current.account, plan, catalog, observed_at)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn record_group_rejection(
        &self,
        account: &ProviderAccount,
        model: &str,
        at: SystemTime,
        until: SystemTime,
    ) -> Result<bool, ProviderAdminError> {
        self.merge_observation(account, at, Observation::Rejected { model, until })
            .await
    }

    pub(crate) async fn record_successful_probe(
        &self,
        account: &ProviderAccount,
        model: &str,
        started: SystemTime,
    ) -> Result<bool, ProviderAdminError> {
        // 允许消耗点数的请求成功不能证明套餐额度已经恢复
        if account.auto_use_quota_credits() {
            return Ok(false);
        }
        self.merge_observation(account, started, Observation::SuccessfulProbe(model))
            .await
    }

    pub(crate) async fn record_credit(
        &self,
        account: &ProviderAccount,
        credit: &crate::transport::account::Credit,
        at: SystemTime,
    ) -> Result<bool, ProviderAdminError> {
        self.merge_observation(account, at, Observation::Credit(credit))
            .await
    }

    async fn merge_observation(
        &self,
        account: &ProviderAccount,
        at: SystemTime,
        update: Observation<'_>,
    ) -> Result<bool, ProviderAdminError> {
        // 跨节点并发拒绝以及在途全量刷新都基于同一版本重算，到达顺序不决定哪个组丢失
        for _ in 0..4 {
            let existing = self
                .accounts
                .get_quotas(std::slice::from_ref(account.id()))
                .await
                .map_err(unavailable)?
                .into_iter()
                .find(|o| &o.account_id == account.id());
            let base = existing.as_ref().map(|o| o.observed_at);
            let previous = existing
                .as_ref()
                .filter(|o| o.expected_revision == account.revision())
                .and_then(|o| parse(o).ok());
            let sampled = previous
                .as_ref()
                .zip(base)
                .map(|(doc, v)| doc.sampled_at(v));
            let mut doc = match update {
                Observation::Full(fresh) => {
                    if sampled.is_some_and(|s| s > at) {
                        return Err(error(Kind::Conflict));
                    }
                    let mut doc = fresh.clone();
                    if let Some((previous, sampled)) = previous.zip(sampled) {
                        doc.retain_usage_starts(&previous, sampled, at);
                        doc.retain_newer_denials(&previous, at);
                        doc.retain_newer_credits(&previous, at);
                    }
                    doc
                }
                Observation::Rejected { model, until } => {
                    let Some(mut doc) = previous else {
                        return Ok(false);
                    };
                    if sampled.is_some_and(|s| s > at) {
                        return Ok(true);
                    }
                    if !doc.record_rejection(model, at, until) {
                        return Ok(false);
                    }
                    doc.sampled_at = sampled;
                    doc
                }
                Observation::SuccessfulProbe(model) => {
                    let Some(mut doc) = previous else {
                        return Ok(false);
                    };
                    if sampled.is_some_and(|s| s > at) || !doc.clear_prior_denial(model, at) {
                        return Ok(false);
                    }
                    doc.sampled_at = sampled;
                    doc
                }
                Observation::Credit(credit) => {
                    let Some(mut doc) = previous else {
                        return Ok(false);
                    };
                    if sampled.is_some_and(|s| s > at)
                        || doc.credits_sampled_at.is_some_and(|s| s > at)
                        || !doc.replace_credit(credit.clone(), at)
                    {
                        return Ok(false);
                    }
                    doc.sampled_at = sampled;
                    doc
                }
            };
            // PostgreSQL 的时间列以微秒存储，每次合并都需要不同的版本
            let version = base.map_or(at, |last| at.max(last + Duration::from_micros(1)));
            if matches!(update, Observation::Full(_)) && version != at {
                doc.sampled_at = Some(at);
            }
            // 任一组的拒绝尚未到期就保留限流提示，整号放行时间独立判定
            let group_limited_until = doc
                .summary
                .groups
                .iter()
                .filter_map(|group| doc.denial_until(group, version))
                .max();
            let state = doc
                .account_state(version, version, account.auto_use_quota_credits())
                .with_group_limited_until(group_limited_until);
            let quota =
                serde_json::to_value(&doc).map_err(|e| error(Kind::Internal).with_source(e))?;
            let observation = QuotaObservation {
                merge_base: Some(QuotaMergeBase { observed_at: base }),
                quota_pause: None,
                expected_connection: Some(gateway_core::account::UpstreamConnection::for_account(
                    account,
                )),
                account_id: account.id().clone(),
                expected_revision: account.revision(),
                quota: OpaqueProviderData::new(
                    quota
                        .as_object()
                        .cloned()
                        .ok_or_else(|| error(Kind::Internal))?,
                ),
                plan_type: doc.plan_type(),
                observed_at: version,
                state,
            };
            if self
                .accounts
                .compare_and_swap_quota(observation)
                .await
                .map_err(unavailable)?
                == QuotaWriteOutcome::Updated
            {
                return Ok(true);
            }
        }
        Err(error(Kind::Conflict))
    }

    async fn upstream_result<T>(
        &self,
        account: &gateway_core::account::ProviderAccount,
        observed_at: SystemTime,
        result: Result<T, gateway_core::error::ProviderError>,
    ) -> Result<T, ProviderAdminError> {
        match result {
            Ok(value) => Ok(value),
            Err(failure)
                if failure.kind() == gateway_core::error::ProviderErrorKind::NoEligibleAccount =>
            {
                Err(error(Kind::Conflict).with_source(failure))
            }
            Err(failure) => {
                super::super::record_account_failure(self.accounts.as_ref(), account, &failure)
                    .await;
                let retry_after = failure.retry_after();
                let failure = upstream(failure);
                let mut retries = self
                    .retries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if retries
                    .get(account.id())
                    .is_some_and(|retry| retry.observed_at > observed_at)
                {
                    return Err(failure);
                }
                let count = retries
                    .get(account.id())
                    .filter(|r| {
                        r.revision == account.revision()
                            && r.proxy.as_ref() == account.outbound_proxy()
                    })
                    .map_or(1, |r| r.failures.saturating_add(1));
                let delay = super::QUERY_RETRY_INITIAL
                    .saturating_mul(2_u32.saturating_pow(count.saturating_sub(1)))
                    .min(super::QUERY_RETRY_MAX)
                    .max(retry_after.unwrap_or_default());
                let now = tokio::time::Instant::now();
                retries.insert(
                    account.id().clone(),
                    RetryState {
                        revision: account.revision(),
                        proxy: account.outbound_proxy().cloned(),
                        failures: count,
                        observed_at,
                        after: now
                            .checked_add(delay)
                            .unwrap_or(now + super::QUERY_RETRY_MAX),
                        // 退避只保留安全分类，不长时间持有上游响应和诊断正文
                        error: error(failure.kind()).with_problem(ProviderError::QuotaBackoff),
                    },
                );
                Err(failure)
            }
        }
    }

    pub(crate) async fn scheduling(
        &self,
        accounts: &[ProviderAccount],
        model: &str,
        warmup_group: Option<&str>,
    ) -> Result<BTreeMap<ProviderAccountId, CandidateQuota>, ProviderAdminError> {
        let owners: BTreeMap<_, _> = accounts
            .iter()
            .filter(|a| a.authentication_kind() == "oauth")
            .map(|a| (a.id().clone(), a))
            .collect();
        let ids: Vec<_> = owners.keys().cloned().collect();
        let observations = self.accounts.get_quotas(&ids).await.map_err(unavailable)?;
        let now = SystemTime::now();
        observations
            .into_iter()
            .filter_map(|o| {
                owners
                    .get(&o.account_id)
                    .filter(|a| a.revision() == o.expected_revision)
                    .map(|account| (o, account))
            })
            .map(|(o, account)| {
                let document = parse(&o)?;
                let (exhausted, signals) = document.model_signals(
                    model,
                    warmup_group.is_none() && account.auto_use_quota_credits(),
                    o.observed_at,
                    now,
                );
                let limited = document
                    .limit_until(model, account.quota_settings(), now)
                    .is_some();
                let invalid_group =
                    warmup_group.is_some_and(|key| !document.can_warm_group(model, key, now));
                let quota = CandidateQuota {
                    exhausted: exhausted || limited || invalid_group,
                    signals,
                    plan_type: document.plan_type(),
                    plan_display: document.plan_display().map(str::to_owned),
                };
                Ok((o.account_id, quota))
            })
            .collect()
    }

    pub(crate) async fn reconcile(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), WorkerTaskError> {
        cancel
            .run_until_cancelled(self.refresh_due_accounts())
            .await
            .unwrap_or(Ok(()))
    }

    async fn sync_window_refreshes(
        &self,
        refreshes: &mut BTreeMap<ProviderAccountId, WindowRefresh>,
        versions: &BTreeMap<ProviderAccountId, QuotaObservationVersion>,
    ) -> Result<(), WorkerTaskError> {
        // 周期扫描只为新版本读取完整额度文档，未使用的窗口也记住已检查的版本
        refreshes.retain(|id, entry| versions.get(id) == Some(&entry.version));
        let changed: Vec<_> = versions
            .keys()
            .filter(|id| !refreshes.contains_key(*id))
            .cloned()
            .collect();
        let mut outcome = Ok(());
        for ids in changed.chunks(32) {
            let observations = self.accounts.get_quotas(ids).await.map_err(|e| {
                WorkerTaskError::safe("读取 Antigravity 额度窗口失败").with_source(e)
            })?;
            for observation in observations {
                let Some(version) = versions.get(&observation.account_id) else {
                    continue;
                };
                if version.credential_revision != observation.expected_revision
                    || version.observed_at != observation.observed_at
                {
                    continue;
                }
                let (due_at, sampled_at) = match parse(&observation) {
                    Ok(doc) => (
                        doc.next_window_refresh(version.observed_at),
                        doc.sampled_at(version.observed_at),
                    ),
                    Err(e) => {
                        outcome =
                            Err(WorkerTaskError::safe("解析 Antigravity 额度窗口失败")
                                .with_source(e));
                        (None, version.observed_at)
                    }
                };
                refreshes.insert(
                    observation.account_id,
                    WindowRefresh {
                        version: version.clone(),
                        due_at,
                        sampled_at,
                    },
                );
            }
        }
        outcome
    }

    async fn refresh_due_accounts(&self) -> Result<(), WorkerTaskError> {
        if !self
            .credentials
            .background_refresh_enabled()
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 查询模式失败").with_source(e))?
        {
            return Ok(());
        }
        let mut accounts = self
            .accounts
            .list_for_provider(&self.kind, false)
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 账号失败").with_source(e))?;
        accounts.retain(|a| {
            a.enabled()
                && a.authentication_kind() == "oauth"
                && !matches!(
                    a.credential_state(),
                    gateway_core::account::CredentialState::Invalid
                        | gateway_core::account::CredentialState::Banned
                )
        });
        {
            let mut retries = self
                .retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            retries.retain(|id, retry| {
                accounts.iter().any(|a| {
                    a.id() == id
                        && a.revision() == retry.revision
                        && a.outbound_proxy() == retry.proxy.as_ref()
                })
            });
        }
        accounts.retain(|account| self.retry_error(account).is_none());
        let ids: Vec<_> = accounts.iter().map(|a| a.id().clone()).collect();
        let mut observations: BTreeMap<_, _> = self
            .accounts
            .get_quota_versions(&ids)
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 额度版本失败").with_source(e))?
            .into_iter()
            .map(|o| (o.account_id.clone(), o))
            .collect();
        let mut refreshes = self.window_refreshes.lock().await;
        let mut outcome = self
            .sync_window_refreshes(&mut refreshes, &observations)
            .await;
        let now = SystemTime::now();
        let interval = Duration::from_secs(300);
        let stale_before = now - interval;
        let mut due = Vec::new();
        let mut stale = Vec::new();
        for account in &accounts {
            let snapshot = observations
                .remove(account.id())
                .filter(|s| s.credential_revision == account.revision());
            match snapshot {
                None => due.push(account.id().clone()),
                Some(_)
                    if account.quota().exhaustion_refresh_due(now, interval)
                        || refreshes
                            .get(account.id())
                            .is_some_and(|entry| entry.is_due(now)) =>
                {
                    due.push(account.id().clone())
                }
                Some(mut s)
                    if !account.quota().is_exhausted()
                        && refreshes
                            .get(account.id())
                            .is_some_and(|entry| entry.sampled_at <= stale_before) =>
                {
                    // 积分余额与拒绝反馈不会刷新窗口百分比，使用记录应与全量查询时间比较
                    s.observed_at = refreshes[account.id()].sampled_at;
                    stale.push(s)
                }
                Some(_) => {}
            }
        }
        if !stale.is_empty() {
            // 用量读取失败时，独立执行已选出的首查和到期复查
            match self.accounts.accounts_used_since_quota(&stale).await {
                Ok(active) => due.extend(active),
                Err(e) => {
                    outcome =
                        Err(WorkerTaskError::safe("读取 Antigravity 账号使用记录失败")
                            .with_source(e))
                }
            }
        }
        if due.is_empty() {
            return outcome;
        }
        due.sort_unstable();
        let offset = self.cursor.fetch_add(32, Ordering::Relaxed) % due.len();
        due.rotate_left(offset);
        due.truncate(32);
        drop(refreshes);
        let mut results = stream::iter(due)
            .map(|id| async move {
                let result = self.refresh(&id).await;
                (id, result)
            })
            .buffer_unordered(4);
        while let Some((id, result)) = results.next().await {
            if let Err(e) = result
                && !matches!(e.kind(), Kind::Conflict | Kind::CredentialRefreshRequired)
                && outcome.is_ok()
            {
                if self
                    .retries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(&id)
                {
                    tracing::warn!(account_id = %id, error_kind = ?e.kind(), "Antigravity 额度查询失败，等待账号退避");
                } else {
                    outcome = Err(WorkerTaskError::safe("Antigravity 额度存储失败").with_source(e));
                }
            }
        }
        outcome
    }
}

pub(super) fn parse(observation: &QuotaObservation) -> Result<Document, ProviderAdminError> {
    serde_json::from_value(serde_json::Value::Object(
        observation.quota.expose_to_provider().clone(),
    ))
    .map_err(|e| error(Kind::Internal).with_source(e))
}
pub(super) fn unavailable(e: gateway_core::error::StoreError) -> ProviderAdminError {
    error(Kind::Unavailable).with_source(e)
}
fn upstream(e: gateway_core::error::ProviderError) -> ProviderAdminError {
    if e.kind() == gateway_core::error::ProviderErrorKind::Unauthorized {
        error(Kind::CredentialRefreshRequired).with_source(e)
    } else {
        ProviderAdminError::from(ProviderError::PlanOrQuotaFailed).with_source(e)
    }
}

pub(crate) struct QuotaTask(pub(crate) Arc<QuotaService>);
impl ScheduledTask for QuotaTask {
    fn run_cycle(
        &self,
        context: WorkerCycleContext,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move { self.0.reconcile(context.cancellation()).await })
    }
}
