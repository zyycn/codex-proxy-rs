//! 将资源服务确认的模型绑定到授权注册和账号凭据版本

use crate::{
    credential::{CredentialService, oauth::error},
    transport::{Catalog, Model, unsent},
};
use gateway_admin::model::problem::ProviderError as AdminProblem;
use gateway_admin::{
    model::provider_credentials::{ProviderModel, ProviderModels},
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind as AdminKind},
};
use gateway_core::{
    account::{AccountCatalogObservation, ProviderAccountId, StoredAccountCatalog},
    error::{ProviderError, ProviderErrorKind as Kind},
    operation::OperationKind,
    routing::{
        AccountModelMetadata, AgentModelListing, ModelCapabilities, ProviderModelCapabilities,
        UpstreamModelId,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogQuery {
    Read,
    Refresh,
}

const REFRESH_INTERVAL: Duration = Duration::from_secs(3600);

pub(crate) struct CatalogService {
    credentials: Arc<CredentialService>,
    kind: gateway_core::routing::ProviderKind,
    accounts: Arc<dyn gateway_core::account::ProviderAccountStore>,
    registration: String,
    pub(crate) origin: url::Url,
    pub(crate) generation: AtomicU64,
    observed:
        Mutex<BTreeMap<ProviderAccountId, (gateway_core::account::CredentialRevision, SystemTime)>>,
    refresh_cursor: AtomicUsize,
    parsed: Mutex<BTreeMap<bytes::Bytes, Arc<Catalog>>>,
    queries: super::query::Queries<(Arc<Catalog>, SystemTime)>,
}

impl CatalogService {
    pub(crate) fn new(
        kind: gateway_core::routing::ProviderKind,
        accounts: Arc<dyn gateway_core::account::ProviderAccountStore>,
        credentials: Arc<CredentialService>,
        registration: String,
        origin: url::Url,
    ) -> Self {
        Self {
            kind,
            accounts,
            credentials,
            registration,
            origin,
            generation: AtomicU64::new(0),
            observed: Mutex::default(),
            refresh_cursor: AtomicUsize::new(0),
            parsed: Default::default(),
            queries: Default::default(),
        }
    }

    pub(crate) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) async fn catalogs(
        &self,
    ) -> Result<Vec<(Vec<AccountCatalogObservation>, Arc<Catalog>)>, ProviderError> {
        let registration = &self.registration;
        let docs = self
            .accounts
            .load_account_catalogs(&self.kind)
            .await
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?;
        let mut parsed = self
            .parsed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 每次仍读取 Store 的实时归属，只复用未变正文的解析结果
        let mut retained: BTreeMap<bytes::Bytes, Arc<Catalog>> = BTreeMap::new();
        let mut changed = false;
        let mut result = Vec::new();
        for StoredAccountCatalog { accounts, document } in docs {
            let accounts: Vec<_> = accounts
                .into_iter()
                .filter(|a| {
                    a.etag.as_ref() == Some(registration)
                        || a.etag.as_deref() == Some("genai_api_key_v1")
                })
                .collect();
            if !accounts.is_empty() {
                let catalog = match retained.get(&document).or_else(|| parsed.get(&document)) {
                    Some(catalog) => catalog.clone(),
                    None => {
                        changed = true;
                        Arc::new(serde_json::from_slice::<Catalog>(&document).map_err(|e| {
                            unsent(Kind::ProviderInfrastructureUnavailable).with_source(e)
                        })?)
                    }
                };
                retained.insert(document, catalog.clone());
                result.push((accounts, catalog));
            }
        }
        *parsed = retained;
        let observations = result
            .iter()
            .flat_map(|(accounts, _)| accounts.iter())
            .map(|a| (a.account_id.clone(), (a.revision, a.observed_at)))
            .collect();
        let mut observed = self
            .observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if changed || *observed != observations {
            *observed = observations;
            self.invalidate();
        }
        Ok(result)
    }

    pub(crate) async fn capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        #[derive(Default)]
        struct ModelAccounts {
            metadata: BTreeMap<ProviderAccountId, AccountModelMetadata>,
            operations: BTreeMap<OperationKind, BTreeSet<ProviderAccountId>>,
        }
        let mut members = BTreeMap::<UpstreamModelId, ModelAccounts>::new();
        let mut groups = BTreeMap::new();
        let mut search_models = BTreeMap::new();
        for (accounts, catalog) in self.catalogs().await? {
            super::model_groups::collect(&mut groups, &catalog, &accounts);
            if let Some(search_model) = catalog
                .web_search_model()
                .and_then(|id| UpstreamModelId::new(id).ok())
            {
                search_models.extend(
                    accounts
                        .iter()
                        .map(|a| (a.account_id.clone(), search_model.clone())),
                );
            }
            let discovery_order = catalog.discovery_order();
            for (key, model) in &catalog.models {
                let id = UpstreamModelId::new(key.clone()).map_err(|_| unsent(Kind::Protocol))?;
                let member = members.entry(id.clone()).or_default();
                for (method, operation) in [
                    ("generateContent", OperationKind::Generate),
                    ("countTokens", OperationKind::CountTokens),
                ] {
                    if model.supports_method(method) {
                        member
                            .operations
                            .entry(operation)
                            .or_default()
                            .extend(accounts.iter().map(|account| account.account_id.clone()));
                    }
                }
                let metadata = account_metadata(&id, model, discovery_order.as_ref());
                member.metadata.extend(
                    accounts
                        .iter()
                        .map(|a| (a.account_id.clone(), metadata.clone())),
                );
            }
        }
        let capabilities = |model: ModelCapabilities| {
            model
                .with_native_web_search_helper(
                    "gemini-3.1-flash-lite-preview",
                    search_models.clone(),
                )
                .with_generation_protocol(gateway_protocol::genai::GENAI_PROTOCOL)
                .with_translated_generation_protocols([
                    gateway_protocol::chat_completions::CHAT_PROTOCOL,
                ])
                .with_upstream_feature_validation()
        };
        let mut models = BTreeMap::new();
        for (id, member) in members {
            let accounts = member.metadata.keys().cloned().collect();
            let model = ProviderModelCapabilities::new(
                id.clone(),
                capabilities(ModelCapabilities::from_operation_accounts(
                    member.operations,
                    None,
                ))
                .with_account_metadata(member.metadata),
            );
            models.insert(id, model.with_catalog_accounts(accounts));
        }
        // 上游已有同名实体时保留原生型号，不让其他账号的分组覆盖它
        for (id, variants) in groups {
            models.entry(id.clone()).or_insert_with(|| {
                let accounts = variants
                    .values()
                    .flat_map(|v| v.accounts.iter().cloned())
                    .collect();
                ProviderModelCapabilities::new(
                    id,
                    capabilities(ModelCapabilities::new(
                        [OperationKind::Generate].into(),
                        None,
                    ))
                    .with_reasoning_variants(variants),
                )
                .with_catalog_accounts(accounts)
            });
        }
        Ok(models.into_values().collect())
    }

    pub(crate) async fn client_model_catalog(
        &self,
        scope: &gateway_core::account::scope::FrozenAccountScope,
    ) -> Result<Vec<gateway_core::routing::ProviderModelDescriptor>, ProviderError> {
        use gateway_core::{
            operation::RawJsonPayload,
            routing::{ProviderModelContent, ProviderModelDescriptor},
        };
        let mut selected = BTreeMap::new();
        for (accounts, catalog) in self.catalogs().await? {
            for (id, model) in &catalog.models {
                let Some(account) = accounts
                    .iter()
                    .filter(|account| scope.allows_model(&account.account_id, id))
                    .min_by_key(|account| &account.account_id)
                else {
                    continue;
                };
                // 同名模型选择一个完整的授权来源，不跨账号拼接字段
                if selected
                    .get(id)
                    .is_some_and(|(source, _)| source <= &account.account_id)
                {
                    continue;
                }
                let mut model = model.clone();
                model.0.remove("quotaInfo");
                let body = serde_json::to_vec(&model).map_err(|_| unsent(Kind::Protocol))?;
                selected.insert(id.clone(), (account.account_id.clone(), body));
            }
        }
        selected
            .into_iter()
            .map(|(id, (_, body))| {
                Ok(ProviderModelDescriptor {
                    feature_sources: BTreeMap::new(),
                    model: UpstreamModelId::new(id).map_err(|_| unsent(Kind::Protocol))?,
                    content: ProviderModelContent::Native(
                        RawJsonPayload::new(gateway_protocol::genai::GENAI_PROTOCOL, body.into())
                            .map_err(|_| unsent(Kind::Protocol))?,
                    ),
                })
            })
            .collect()
    }

    pub(crate) async fn account_changed(
        &self,
        id: &ProviderAccountId,
        created: bool,
    ) -> Result<(), ProviderAdminError> {
        // 新 OAuth 账号的首次额度观测同时获取目录，API Key 仍需独立发现模型
        if created
            && self
                .accounts
                .get_account(id)
                .await
                .map_err(|e| error(AdminKind::Unavailable).with_source(e))?
                .is_some_and(|account| account.authentication_kind() == "oauth")
        {
            return Ok(());
        }
        self.account_models(id, CatalogQuery::Read)
            .await
            .map(|_| ())
    }

    pub(crate) async fn account_models(
        &self,
        id: &ProviderAccountId,
        query: CatalogQuery,
    ) -> Result<ProviderModels, ProviderAdminError> {
        let current = self.credentials.current(id).await?;
        if query == CatalogQuery::Read {
            use gateway_core::account::CredentialState;

            let account = &current.account;
            // 暂停期间允许查看同版本的本地目录，其他账号沿用可发布目录的资格
            let paused = !account.outbound_allowed();
            let active = account.enabled()
                && matches!(
                    account.credential_state(),
                    CredentialState::Unknown | CredentialState::Ready
                )
                && account
                    .access_token_expires_at()
                    .is_none_or(|expiry| expiry > SystemTime::now());
            if (paused || active)
                && let Some((observation, document)) = self
                    .accounts
                    .load_local_catalog(account)
                    .await
                    .map_err(|e| error(AdminKind::Unavailable).with_source(e))?
                && observation.etag.as_deref() == Some(self.catalog_etag(account))
            {
                let catalog = serde_json::from_slice(&document)
                    .map_err(|e| error(AdminKind::Unavailable).with_source(e))?;
                return admin_models(&catalog, observation.observed_at);
            }
            if paused {
                return Err(error(AdminKind::Conflict));
            }
            if matches!(
                account.credential_state(),
                CredentialState::Invalid | CredentialState::Banned
            ) || (account.authentication_kind() == "oauth"
                && !self.credentials.background_refresh_enabled().await?)
            {
                return Ok(ProviderModels {
                    models: Vec::new(),
                    observed_at: None,
                });
            }
        }
        if current.account.authentication_kind() == super::api_key::API_KEY {
            let material = super::api_key::ApiKeyMaterial::load(&current)?;
            let client = self
                .credentials
                .clients
                .genai(
                    self.accounts.outbound_policy(),
                    material.base_url,
                    &current.account,
                    &[],
                )
                .map_err(|e| error(AdminKind::Unavailable).with_source(e))?;
            let observed_at = SystemTime::now();
            let result = client.catalog(&material.api_key).await;
            if let Err(failure) = &result {
                super::record_account_failure(self.accounts.as_ref(), &current.account, failure)
                    .await;
            }
            let catalog = result.map_err(|e| {
                if e.kind() == Kind::NoEligibleAccount {
                    return error(AdminKind::Conflict).with_source(e);
                }
                ProviderAdminError::from(AdminProblem::CatalogFailed).with_source(e)
            })?;
            return self
                .publish(&current.account, None, catalog, observed_at)
                .await;
        }
        let profile = self.credentials.request_profile().await?;
        let (catalog, observed_at) = self.fetch(&current, &profile).await?;
        self.publish(
            &current.account,
            current.account.plan_type().map(str::to_owned),
            (*catalog).clone(),
            observed_at,
        )
        .await
    }

    async fn fetch(
        &self,
        current: &gateway_core::account::LoadedCredential,
        profile: &crate::profile::ClientProfile,
    ) -> Result<(Arc<Catalog>, SystemTime), ProviderAdminError> {
        self.queries
            .run(
                super::query::QueryIdentity::new(&current.account, profile),
                async {
                    let material = self
                        .credentials
                        .material(current)
                        .map_err(|e| error(AdminKind::CredentialRefreshRequired).with_source(e))?;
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
                        .map_err(|e| error(AdminKind::Unavailable).with_source(e))?;
                    let observed_at = SystemTime::now();
                    let result = async {
                        let discovery = client.discover(&material.access_token, false).await?;
                        client
                            .catalog(&material.access_token, &discovery.route)
                            .await
                    }
                    .await;
                    if let Err(failure) = &result {
                        super::record_account_failure(
                            self.accounts.as_ref(),
                            &current.account,
                            failure,
                        )
                        .await;
                    }
                    result
                        .map(|catalog| (Arc::new(catalog), observed_at))
                        .map_err(|e| match e.kind() {
                            Kind::NoEligibleAccount => error(AdminKind::Conflict).with_source(e),
                            Kind::Unauthorized => {
                                error(AdminKind::CredentialRefreshRequired).with_source(e)
                            }
                            _ => {
                                ProviderAdminError::from(AdminProblem::CatalogFailed).with_source(e)
                            }
                        })
                },
            )
            .await
    }

    pub(super) async fn fresh(
        &self,
        account: &gateway_core::account::ProviderAccount,
        plan: &str,
    ) -> Result<Option<Arc<Catalog>>, ProviderAdminError> {
        Ok(self
            .catalogs()
            .await
            .map_err(|e| error(AdminKind::Unavailable).with_source(e))?
            .into_iter()
            .find_map(|(owners, catalog)| {
                owners
                    .iter()
                    .any(|owner| {
                        &owner.account_id == account.id()
                            && owner.revision == account.revision()
                            && owner.plan.as_deref() == Some(plan)
                            && owner.observed_at.elapsed().unwrap_or_default() < REFRESH_INTERVAL
                    })
                    .then_some(catalog)
                    .filter(|catalog| catalog.route.is_projectless())
            }))
    }

    pub(crate) fn catalog_etag(&self, account: &gateway_core::account::ProviderAccount) -> &str {
        if account.authentication_kind() == super::api_key::API_KEY {
            "genai_api_key_v1"
        } else {
            &self.registration
        }
    }

    pub(crate) async fn publish(
        &self,
        account: &gateway_core::account::ProviderAccount,
        plan: Option<String>,
        mut catalog: Catalog,
        observed_at: SystemTime,
    ) -> Result<ProviderModels, ProviderAdminError> {
        // 模型目录只拥有能力事实，易变的额度由独立快照保存
        for model in catalog.models.values_mut() {
            model.0.remove("quotaInfo");
        }
        let observed = AccountCatalogObservation {
            account_id: account.id().clone(),
            revision: account.revision(),
            plan,
            etag: Some(self.catalog_etag(account).to_owned()),
            observed_at,
        };
        let body = serde_json::to_vec(&catalog).map_err(|_| error(AdminKind::Internal))?;
        if !self
            .accounts
            .save_account_catalog(&observed, &body)
            .await
            .map_err(|e| error(AdminKind::Unavailable).with_source(e))?
        {
            return Err(error(AdminKind::Conflict));
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        admin_models(&catalog, observed_at)
    }
}

fn account_metadata(
    id: &UpstreamModelId,
    model: &Model,
    agent_order: Option<&BTreeMap<String, usize>>,
) -> AccountModelMetadata {
    let agent_listing = match agent_order {
        None => AgentModelListing::Unspecified,
        Some(order) => match order.get(id.as_str()) {
            Some(&order) => AgentModelListing::Listed {
                order,
                display_name: if model.name().trim().is_empty() {
                    id.as_str().to_owned()
                } else {
                    model.name().to_owned()
                },
            },
            None => AgentModelListing::Hidden,
        },
    };
    AccountModelMetadata {
        agent_listing,
        max_output_tokens: model.max_output_tokens(),
    }
}

fn admin_models(
    catalog: &Catalog,
    observed: SystemTime,
) -> Result<ProviderModels, ProviderAdminError> {
    let models = catalog
        .models
        .iter()
        .map(|(id, m)| {
            Ok(ProviderModel {
                daybreak: Vec::new(),
                name: if m.name().is_empty() {
                    id.clone()
                } else {
                    m.name().to_owned()
                },
                id: UpstreamModelId::new(id.clone()).map_err(|_| error(AdminKind::Invalid))?,
            })
        })
        .collect::<Result<_, ProviderAdminError>>()?;
    Ok(ProviderModels {
        models,
        observed_at: Some(observed.into()),
    })
}

pub(crate) struct CatalogTask(pub(crate) Arc<CatalogService>);
impl gateway_core::task::ScheduledTask for CatalogTask {
    fn run_cycle(
        &self,
        context: gateway_core::task::WorkerCycleContext,
    ) -> futures::future::BoxFuture<'_, Result<(), gateway_core::task::WorkerTaskError>> {
        Box::pin(async move { self.0.reconcile(context.cancellation()).await })
    }
}
impl CatalogService {
    pub(crate) async fn reconcile(
        &self,
        cancellation: &gateway_core::lifecycle::CancellationToken,
    ) -> Result<(), gateway_core::task::WorkerTaskError> {
        cancellation
            .run_until_cancelled(self.refresh_due_accounts())
            .await
            .unwrap_or(Ok(()))
    }

    async fn refresh_due_accounts(&self) -> Result<(), gateway_core::task::WorkerTaskError> {
        use futures::{StreamExt, stream};
        use gateway_core::task::WorkerTaskError;
        // 用已提交的观测判断哪些账号到期，查询模式只控制发往上游的刷新
        let catalogs = self
            .catalogs()
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 目录失败").with_source(e))?;
        let observations: BTreeMap<_, _> = catalogs
            .into_iter()
            .flat_map(|(accounts, _)| accounts)
            .map(|a| (a.account_id.clone(), a))
            .collect();
        let mut due = self
            .accounts
            .list_for_provider(&self.kind, false)
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 账号失败").with_source(e))?;
        due.retain(|account| {
            !matches!(
                account.credential_state(),
                gateway_core::account::CredentialState::Invalid
                    | gateway_core::account::CredentialState::Banned
            ) && matches!(account.authentication_kind(), "oauth" | "api_key")
                && observations.get(account.id()).is_none_or(|observation| {
                    observation.revision != account.revision()
                        || observation.observed_at.elapsed().unwrap_or_default() >= REFRESH_INTERVAL
                })
        });

        let mut first_error = None;
        if due
            .iter()
            .any(|account| account.authentication_kind() == "oauth")
        {
            let scheduled = self
                .credentials
                .background_refresh_enabled()
                .await
                .unwrap_or_else(|error| {
                    first_error = Some(error);
                    false
                });
            if !scheduled {
                due.retain(|account| account.authentication_kind() != "oauth");
            }
        }
        due.sort_by(|a, b| a.id().cmp(b.id()));
        // 超出单批上限时轮转，持续失败的账号不能阻塞后面的目录修复
        if due.len() > 32 {
            let offset = self.refresh_cursor.fetch_add(32, Ordering::Relaxed) % due.len();
            due.rotate_left(offset);
            due.truncate(32);
        }
        let mut updates = stream::iter(due)
            .map(|account| async move {
                self.account_models(account.id(), CatalogQuery::Refresh)
                    .await
            })
            .buffer_unordered(4);
        while let Some(result) = updates.next().await {
            if let Err(error) = result
                && !matches!(
                    error.kind(),
                    AdminKind::Conflict | AdminKind::CredentialRefreshRequired
                )
            {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), |error| {
            Err(WorkerTaskError::safe("部分 Antigravity 模型目录刷新失败").with_source(error))
        })
    }
}
