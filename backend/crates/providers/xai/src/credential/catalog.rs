//! xAI OAuth account 的实时模型目录与可重建 TTL cache 边界

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_core::account::{
    CredentialState, OpaqueProviderData, ProviderAccount, ProviderAccountId,
};
use gateway_core::provider_ports::{
    ProviderCatalogCacheKey, ProviderCatalogCachePort, ProviderCatalogScope,
    ProviderRuntimePolicyPort,
};
use gateway_core::routing::{ProviderCatalogGeneration, ProviderKind};

use super::repository::{GrokCredentialRepository, LoadedGrokRuntimeCredential};
use crate::XaiWireProfileState;
use crate::transport::catalog::{MAX_CATALOG_MODELS, valid_catalog_model_id, validate_etag};
use crate::{
    GrokCatalogModel, GrokModelCatalogClient, GrokModelCatalogSession, GrokModelCatalogSnapshot,
    GrokModelCatalogTransport, SecretValue,
};

const CATALOG_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const MAX_CATALOG_FETCH_ATTEMPTS: usize = 3;
const CATALOG_CREDENTIAL_BATCH_SIZE: usize = 128;

/// 官方 `/v1/models` 形成的一个 account 完整模型集合
#[derive(Clone, PartialEq, Eq)]
pub struct GrokCredentialCatalogSeed {
    etag: Option<String>,
    model_slugs: Vec<String>,
}

impl GrokCredentialCatalogSeed {
    pub fn new<I, S>(models: I, etag: Option<String>) -> Result<Self, GrokCredentialCatalogError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut model_slugs = models.into_iter().map(Into::into).collect::<Vec<_>>();
        if model_slugs.is_empty()
            || model_slugs.len() > MAX_CATALOG_MODELS
            || model_slugs
                .iter()
                .any(|model| !valid_catalog_model_id(model))
        {
            return Err(GrokCredentialCatalogError::InvalidCredentialData);
        }
        model_slugs.sort();
        if model_slugs.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(GrokCredentialCatalogError::ConflictingModelFacts);
        }
        let etag = etag
            .map(|value| validate_etag(&value))
            .transpose()
            .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?;
        Ok(Self { etag, model_slugs })
    }

    fn from_snapshot(
        snapshot: &GrokModelCatalogSnapshot,
    ) -> Result<Self, GrokCredentialCatalogError> {
        Self::new(
            snapshot
                .models()
                .iter()
                .map(|model| model.request_model().as_str()),
            snapshot.etag().map(str::to_owned),
        )
    }

    #[must_use]
    pub fn permits(&self, model: &str) -> bool {
        self.model_slugs
            .binary_search_by(|candidate| candidate.as_str().cmp(model))
            .is_ok()
    }

    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.model_slugs
    }

    #[must_use]
    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }
}

impl fmt::Debug for GrokCredentialCatalogSeed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokCredentialCatalogSeed")
            .field("model_count", &self.model_slugs.len())
            .field("etag", &self.etag.as_ref().map(|_| "[PRESENT]"))
            .finish()
    }
}

/// OAuth 按套餐、API Key 按账号和凭据版本划分目录作用域
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GrokCatalogScope(ProviderCatalogScope);

impl GrokCatalogScope {
    /// 按认证类型从账号事实构造目录作用域
    pub fn for_account(account: &ProviderAccount) -> Result<Self, GrokCatalogCacheError> {
        if account.authentication_kind() == super::XAI_AUTHENTICATION_KIND_API_KEY {
            return ProviderCatalogScope::new(format!(
                "account:{}:revision:{}",
                account.id().as_str(),
                account.revision().get()
            ))
            .map(Self)
            .map_err(|_| GrokCatalogCacheError::InvalidData);
        }
        let plan = account
            .plan_type()
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "unknown".to_owned());
        ProviderCatalogScope::new(format!("plan:{plan}"))
            .map(Self)
            .map_err(|_| GrokCatalogCacheError::InvalidData)
    }

    /// 返回稳定的 Provider-owned 作用域
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Redis/内存 TTL cache 中的一条可重建套餐 catalog
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrokPlanCatalog {
    scope: GrokCatalogScope,
    observed_at: DateTime<Utc>,
    seed: GrokCredentialCatalogSeed,
}

impl GrokPlanCatalog {
    #[must_use]
    pub const fn new(
        scope: GrokCatalogScope,
        observed_at: DateTime<Utc>,
        seed: GrokCredentialCatalogSeed,
    ) -> Self {
        Self {
            scope,
            observed_at,
            seed,
        }
    }

    #[must_use]
    pub const fn scope(&self) -> &GrokCatalogScope {
        &self.scope
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    #[must_use]
    pub const fn seed(&self) -> &GrokCredentialCatalogSeed {
        &self.seed
    }
}

/// Provider-owned catalog cache；实现只能保存可重建 TTL 数据
#[async_trait]
pub trait GrokCredentialCatalogCache: Send + Sync {
    async fn replace(&self, catalog: GrokPlanCatalog) -> Result<(), GrokCatalogCacheError>;

    async fn read(
        &self,
        scope: &GrokCatalogScope,
    ) -> Result<Option<GrokPlanCatalog>, GrokCatalogCacheError>;

    async fn observed_model_support(
        &self,
        scope: &GrokCatalogScope,
        model: &str,
    ) -> Result<Option<bool>, GrokCatalogCacheError>;
}

/// xAI 负责解释 catalog 文档，Store 只保存 opaque JSON
pub struct GrokCatalogCache {
    port: Arc<dyn ProviderCatalogCachePort>,
    provider_kind: ProviderKind,
}

impl GrokCatalogCache {
    pub fn new(port: Arc<dyn ProviderCatalogCachePort>) -> Result<Self, GrokCatalogCacheError> {
        Ok(Self {
            port,
            provider_kind: ProviderKind::new("xai")
                .map_err(|_| GrokCatalogCacheError::InvalidData)?,
        })
    }

    fn observation_key(&self) -> Result<ProviderCatalogCacheKey, GrokCredentialCatalogError> {
        let scope = ProviderCatalogScope::new("observation:v1")
            .map_err(|_| GrokCredentialCatalogError::Cache)?;
        Ok(ProviderCatalogCacheKey::new(
            self.provider_kind.clone(),
            scope,
        ))
    }

    fn key(&self, scope: &GrokCatalogScope) -> ProviderCatalogCacheKey {
        ProviderCatalogCacheKey::new(self.provider_kind.clone(), scope.0.clone())
    }

    fn encode(catalog: &GrokPlanCatalog) -> OpaqueProviderData {
        let mut document = serde_json::Map::new();
        document.insert("version".to_owned(), serde_json::Value::from(1));
        document.insert(
            "scope".to_owned(),
            serde_json::Value::String(catalog.scope().as_str().to_owned()),
        );
        document.insert(
            "observedAt".to_owned(),
            serde_json::Value::String(catalog.observed_at().to_rfc3339()),
        );
        if let Some(etag) = catalog.seed().etag() {
            document.insert(
                "etag".to_owned(),
                serde_json::Value::String(etag.to_owned()),
            );
        }
        document.insert(
            "models".to_owned(),
            serde_json::Value::Array(
                catalog
                    .seed()
                    .models()
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
        OpaqueProviderData::new(document)
    }

    fn decode(
        scope: &GrokCatalogScope,
        document: OpaqueProviderData,
    ) -> Result<GrokPlanCatalog, GrokCatalogCacheError> {
        let mut fields = document.into_inner();
        if fields.remove("version").and_then(|value| value.as_u64()) != Some(1) {
            return Err(GrokCatalogCacheError::InvalidData);
        }
        if fields
            .remove("scope")
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
            .as_deref()
            != Some(scope.as_str())
        {
            return Err(GrokCatalogCacheError::InvalidData);
        }
        let observed_at = fields
            .remove("observedAt")
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
            .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
            .map(|value| value.with_timezone(&Utc))
            .ok_or(GrokCatalogCacheError::InvalidData)?;
        let etag = match fields.remove("etag") {
            None => None,
            Some(serde_json::Value::String(value)) => Some(value),
            Some(_) => return Err(GrokCatalogCacheError::InvalidData),
        };
        let models = fields
            .remove("models")
            .and_then(|value| value.as_array().cloned())
            .ok_or(GrokCatalogCacheError::InvalidData)?
            .into_iter()
            .map(|value| {
                value
                    .as_str()
                    .map(ToOwned::to_owned)
                    .ok_or(GrokCatalogCacheError::InvalidData)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !fields.is_empty() {
            return Err(GrokCatalogCacheError::InvalidData);
        }
        let seed = GrokCredentialCatalogSeed::new(models, etag)
            .map_err(|_| GrokCatalogCacheError::InvalidData)?;
        Ok(GrokPlanCatalog::new(scope.clone(), observed_at, seed))
    }
}

#[async_trait]
impl GrokCredentialCatalogCache for GrokCatalogCache {
    async fn replace(&self, catalog: GrokPlanCatalog) -> Result<(), GrokCatalogCacheError> {
        self.port
            .replace(
                &self.key(catalog.scope()),
                &Self::encode(&catalog),
                CATALOG_CACHE_TTL,
            )
            .await
            .map_err(|_| GrokCatalogCacheError::Unavailable)
    }

    async fn read(
        &self,
        scope: &GrokCatalogScope,
    ) -> Result<Option<GrokPlanCatalog>, GrokCatalogCacheError> {
        let Some(document) = self
            .port
            .read(&self.key(scope))
            .await
            .map_err(|_| GrokCatalogCacheError::Unavailable)?
        else {
            return Ok(None);
        };
        // cache 只保存可重建 TTL 数据：损坏条目按 miss 丢弃，由调用方实时重建
        match Self::decode(scope, document) {
            Ok(catalog) => Ok(Some(catalog)),
            Err(_) => {
                tracing::warn!(
                    scope = scope.as_str(),
                    "discarding corrupt xAI model catalog cache entry"
                );
                Ok(None)
            }
        }
    }

    async fn observed_model_support(
        &self,
        scope: &GrokCatalogScope,
        model: &str,
    ) -> Result<Option<bool>, GrokCatalogCacheError> {
        Ok(self
            .read(scope)
            .await?
            .map(|catalog| catalog.seed().permits(model)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrokCatalogCacheError {
    #[error("xAI model catalog cache is unavailable")]
    Unavailable,
    #[error("xAI model catalog cache data is invalid")]
    InvalidData,
}

#[derive(Debug, thiserror::Error)]
pub enum GrokCredentialCatalogError {
    #[error("Grok model catalog has no eligible OAuth account")]
    NoEligibleCredential,
    #[error("Grok model catalog credential data is invalid")]
    InvalidCredentialData,
    #[error("Grok model catalog upstream snapshot failed")]
    Upstream,
    #[error("Grok model catalog contains conflicting account-scoped model facts")]
    ConflictingModelFacts,
    #[error("Grok model catalog cache update failed")]
    Cache,
    #[error("Grok client profile is unavailable")]
    Profile(#[source] gateway_core::error::ErrorSource),
    #[error("Grok provider account store is unavailable")]
    Store,
}

#[derive(Clone)]
pub struct GrokCredentialCatalogService {
    repository: GrokCredentialRepository,
    client: Arc<GrokModelCatalogClient>,
    cache: Arc<dyn GrokCredentialCatalogCache>,
    published: Arc<RwLock<PublishedCatalogState>>,
    wire_profile: XaiWireProfileState,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
}

/// 同一目录模型可由多个套餐的成员账号发现
pub(crate) type SourcedCatalogModel = (GrokCatalogModel, BTreeSet<ProviderAccountId>);

#[derive(Default)]
struct PublishedCatalogState {
    generation: u64,
    models: Vec<SourcedCatalogModel>,
    observed: Option<u64>,
}

// 仅作跨进程变更提示，不用于权限或模型选择
// 目录来源和白名单能力都纳入比较
fn catalog_fingerprint(models: &[SourcedCatalogModel]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    models.hash(&mut hasher);
    hasher.finish()
}

impl GrokCredentialCatalogService {
    #[must_use]
    pub fn new(
        repository: GrokCredentialRepository,
        transport: Arc<dyn GrokModelCatalogTransport>,
        cache: Arc<dyn GrokCredentialCatalogCache>,
        wire_profile: XaiWireProfileState,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            repository,
            client: Arc::new(GrokModelCatalogClient::new(transport)),
            cache,
            published: Arc::new(RwLock::new(PublishedCatalogState::default())),
            wire_profile,
            runtime_policy,
        }
    }

    #[must_use]
    pub fn catalog_generation(&self) -> ProviderCatalogGeneration {
        let published = self
            .published
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ProviderCatalogGeneration::new(published.generation)
    }

    /// 优先读取套餐目录 cache；缺失时才用当前账号所属套餐的有限候选集实时填充
    pub async fn cached_or_refresh_account_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<GrokPlanCatalog, GrokCredentialCatalogError> {
        let scope = GrokCatalogScope::for_account(account)
            .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?;
        if let Some(catalog) = self
            .cache
            .read(&scope)
            .await
            .map_err(|_| GrokCredentialCatalogError::Cache)?
        {
            return Ok(catalog);
        }
        self.refresh_account_catalog(account.id()).await
    }

    /// 手动刷新始终优先尝试目标账号，包括已停用的账号
    pub async fn refresh_account_catalog(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<GrokPlanCatalog, GrokCredentialCatalogError> {
        let account = self
            .repository
            .account_by_id(account_id)
            .await
            .map_err(|_| GrokCredentialCatalogError::Store)?
            .ok_or(GrokCredentialCatalogError::NoEligibleCredential)?;
        let pinned = self
            .repository
            .load_sessions(std::slice::from_ref(&account))
            .await
            .map_err(|_| GrokCredentialCatalogError::Store)?
            .pop()
            .ok_or(GrokCredentialCatalogError::NoEligibleCredential)?;
        // 套餐可在两次读取间变化，缓存归属以凭据同一快照中的实际账号为准
        let scope = GrokCatalogScope::for_account(&pinned.account)
            .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?;
        let fallback = pinned.api_base_url.is_none().then_some(account_id);
        let fetched = self
            .fetch_scope_catalog(scope.clone(), vec![pinned], fallback)
            .await?;
        let catalog = GrokPlanCatalog::new(scope, Utc::now(), fetched.seed);
        self.cache
            .replace(catalog.clone())
            .await
            .map_err(|_| GrokCredentialCatalogError::Cache)?;
        Ok(catalog)
    }

    /// 读取当前账号所属套餐的目录 cache，不触发上游请求
    pub async fn read_account_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<GrokPlanCatalog>, GrokCredentialCatalogError> {
        let scope = GrokCatalogScope::for_account(account)
            .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?;
        self.cache
            .read(&scope)
            .await
            .map_err(|_| GrokCredentialCatalogError::Cache)
    }

    /// 快照同时冻结套餐目录及其成员；来源变化也要求重新发布
    pub async fn query_models(
        &self,
    ) -> Result<Vec<SourcedCatalogModel>, GrokCredentialCatalogError> {
        let groups = catalog_candidates_by_scope(self.catalog_candidates(None).await?)?;
        // 单个套餐失败只跳过该套餐，不阻断其他套餐的目录同步
        let mut fetched = Vec::with_capacity(groups.len());
        let mut last_error = None;
        for (scope, candidates) in groups {
            let accounts = candidates
                .iter()
                .map(|candidate| candidate.account.id().clone())
                .collect();
            match self
                .fetch_scope_catalog(scope.clone(), candidates, None)
                .await
            {
                Ok(catalog) => fetched.push((catalog, accounts)),
                Err(error) => {
                    tracing::warn!(
                        scope = scope.as_str(),
                        error = %error,
                        "skipping failed xAI plan catalog scope"
                    );
                    last_error = Some(error);
                }
            }
        }
        if fetched.is_empty() {
            return Err(last_error.unwrap_or(GrokCredentialCatalogError::NoEligibleCredential));
        }
        let models = strict_model_union(&fetched)?;
        let observed_at = Utc::now();
        for (fetched, _) in fetched {
            let scope = fetched.scope.clone();
            if self
                .cache
                .replace(GrokPlanCatalog {
                    scope: fetched.scope,
                    observed_at,
                    seed: fetched.seed,
                })
                .await
                .is_err()
            {
                // cache 是可重建 TTL 数据，单套餐写入失败不阻断目录发布
                tracing::warn!(
                    scope = scope.as_str(),
                    "failed to cache xAI plan catalog scope"
                );
            }
        }
        self.publish_models(&models);

        Ok(models)
    }

    async fn catalog_candidates(
        &self,
        fallback: Option<(&GrokCatalogScope, &ProviderAccountId)>,
    ) -> Result<Vec<LoadedGrokRuntimeCredential>, GrokCredentialCatalogError> {
        let mut accounts = self
            .repository
            .list_accounts_for_provider(None)
            .await
            .map_err(|_| GrokCredentialCatalogError::Store)?;
        accounts.retain(eligible_catalog_account);
        if let Some((scope, target)) = fallback {
            accounts.retain(|account| {
                account.id() != target
                    && GrokCatalogScope::for_account(account).is_ok_and(|actual| &actual == scope)
            });
            accounts.sort_unstable_by(|a, b| a.id().cmp(b.id()));
        }
        let mut candidates = Vec::new();
        let mut remaining = accounts.as_slice();
        while !remaining.is_empty() {
            // 全量发布需要所有可用来源，手动回退只读尚可尝试的同域账号
            let limit = if fallback.is_some() {
                MAX_CATALOG_FETCH_ATTEMPTS - 1 - candidates.len()
            } else {
                CATALOG_CREDENTIAL_BATCH_SIZE
            };
            if limit == 0 {
                break;
            }
            let (batch, rest) = remaining.split_at(limit.min(remaining.len()));
            remaining = rest;
            let loaded = self
                .repository
                .load_sessions(batch)
                .await
                .map_err(|_| GrokCredentialCatalogError::Store)?;
            if let Some((scope, _)) = fallback {
                candidates.extend(loaded.into_iter().filter(|candidate| {
                    eligible_catalog_candidate(candidate)
                        && GrokCatalogScope::for_account(&candidate.account)
                            .is_ok_and(|actual| &actual == scope)
                }));
            } else {
                candidates.extend(loaded);
            }
        }
        Ok(candidates)
    }

    async fn fetch_scope_catalog(
        &self,
        scope: GrokCatalogScope,
        candidates: Vec<LoadedGrokRuntimeCredential>,
        mut fallback_for: Option<&ProviderAccountId>,
    ) -> Result<FetchedCredentialCatalog, GrokCredentialCatalogError> {
        let mut last_error = None;
        let profile = XaiWireProfileState::new(
            self.wire_profile
                .resolve_global_request_profile(self.runtime_policy.as_ref())
                .await
                .map_err(GrokCredentialCatalogError::Profile)?,
        );
        let mut candidates = candidates.into_iter();
        for _ in 0..MAX_CATALOG_FETCH_ATTEMPTS {
            let Some(candidate) = candidates.next() else {
                break;
            };
            match fetch_candidate_catalog(
                &self.client,
                self.repository.egress(candidate.account.id()),
                scope.clone(),
                candidate,
                profile.clone(),
            )
            .await
            {
                Ok(catalog) => return Ok(catalog),
                Err(error) => last_error = Some(error),
            }
            if let Some(target) = fallback_for.take() {
                candidates = self
                    .catalog_candidates(Some((&scope, target)))
                    .await?
                    .into_iter();
            }
        }
        Err(last_error.unwrap_or(GrokCredentialCatalogError::NoEligibleCredential))
    }

    /// 仅周期采集者写变更提示，防止各实例编译快照时相互触发
    pub(crate) async fn refresh_scheduled(
        &self,
        shared: &GrokCatalogCache,
    ) -> Result<(), GrokCredentialCatalogError> {
        let models = self.query_models().await?;
        let fingerprint = catalog_fingerprint(&models);
        let data = OpaqueProviderData::new(serde_json::Map::from_iter([(
            "fingerprint".to_owned(),
            serde_json::Value::from(fingerprint),
        )]));
        if shared
            .port
            .replace(&shared.observation_key()?, &data, CATALOG_CACHE_TTL * 2)
            .await
            .is_err()
        {
            // 采集已完成，缓存不可用不能触发额外上游查询
            tracing::warn!(
                operation = "publish_catalog_observation",
                "xAI 目录变更提示写入失败"
            );
        }
        Ok(())
    }

    /// 套餐缓存只有模型名称，变化时由正常快照编译重新核实完整上游能力
    pub(crate) async fn observe_shared(
        &self,
        shared: &GrokCatalogCache,
    ) -> Result<(), GrokCredentialCatalogError> {
        let Some(data) = shared
            .port
            .read(&shared.observation_key()?)
            .await
            .map_err(|_| GrokCredentialCatalogError::Cache)?
        else {
            return Ok(());
        };
        let fingerprint = data
            .into_inner()
            .get("fingerprint")
            .and_then(serde_json::Value::as_u64)
            .ok_or(GrokCredentialCatalogError::Cache)?;
        let mut state = self
            .published
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.observed.replace(fingerprint) != Some(fingerprint)
            && catalog_fingerprint(&state.models) != fingerprint
        {
            state.generation = state.generation.saturating_add(1);
        }
        Ok(())
    }

    fn publish_models(&self, models: &[SourcedCatalogModel]) {
        let mut published = self
            .published
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if published.models == models {
            return;
        }
        published.models = models.to_vec();
        published.generation = published.generation.saturating_add(1);
    }
}

impl fmt::Debug for GrokCredentialCatalogService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrokCredentialCatalogService")
            .field("repository", &self.repository)
            .field("client", &self.client)
            .field("cache", &"[TTL_CACHE]")
            .finish()
    }
}

struct FetchedCredentialCatalog {
    scope: GrokCatalogScope,
    snapshot: GrokModelCatalogSnapshot,
    seed: GrokCredentialCatalogSeed,
}

fn catalog_candidates_by_scope(
    candidates: Vec<LoadedGrokRuntimeCredential>,
) -> Result<BTreeMap<GrokCatalogScope, Vec<LoadedGrokRuntimeCredential>>, GrokCredentialCatalogError>
{
    let mut groups = BTreeMap::<GrokCatalogScope, Vec<LoadedGrokRuntimeCredential>>::new();
    for candidate in candidates.into_iter().filter(eligible_catalog_candidate) {
        let scope = GrokCatalogScope::for_account(&candidate.account)
            .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?;
        groups.entry(scope).or_default().push(candidate);
    }
    for candidates in groups.values_mut() {
        candidates.sort_by(|left, right| left.account.id().cmp(right.account.id()));
    }
    if groups.is_empty() {
        return Err(GrokCredentialCatalogError::NoEligibleCredential);
    }
    Ok(groups)
}

fn eligible_catalog_candidate(candidate: &LoadedGrokRuntimeCredential) -> bool {
    eligible_catalog_account(&candidate.account)
        && candidate
            .refresh_token_expires_at
            .is_none_or(|expires_at| expires_at > Utc::now())
}

fn eligible_catalog_account(account: &ProviderAccount) -> bool {
    account.enabled()
        && (account.authentication_kind() == super::XAI_AUTHENTICATION_KIND_API_KEY
            || account
                .access_token_expires_at()
                .is_some_and(|expires_at| expires_at > SystemTime::now()))
        && matches!(
            account.credential_state(),
            CredentialState::Unknown | CredentialState::Ready
        )
}

async fn fetch_candidate_catalog(
    client: &GrokModelCatalogClient,
    egress: gateway_egress::AccountEgress,
    scope: GrokCatalogScope,
    candidate: LoadedGrokRuntimeCredential,
    wire_profile: XaiWireProfileState,
) -> Result<FetchedCredentialCatalog, GrokCredentialCatalogError> {
    let session = if let Some(base_url) = candidate.api_base_url {
        GrokModelCatalogSession::api_key(candidate.access_token, base_url, wire_profile)
    } else {
        let upstream_user_id = candidate
            .account
            .upstream_user_id()
            .ok_or(GrokCredentialCatalogError::InvalidCredentialData)?;
        GrokModelCatalogSession::new(
            candidate.access_token,
            SecretValue::new(upstream_user_id),
            candidate
                .account
                .email()
                .map(|value| SecretValue::new(value.to_owned())),
            wire_profile,
        )
    }
    .map_err(|_| GrokCredentialCatalogError::InvalidCredentialData)?
    .with_outbound_proxy(candidate.account.outbound_proxy().cloned());
    let snapshot = egress
        .execute(client.fetch(&session))
        .await
        .map_err(|_| GrokCredentialCatalogError::NoEligibleCredential)?
        .map_err(|_| GrokCredentialCatalogError::Upstream)?;
    let seed = GrokCredentialCatalogSeed::from_snapshot(&snapshot)?;
    Ok(FetchedCredentialCatalog {
        scope,
        snapshot,
        seed,
    })
}

fn strict_model_union(
    fetched: &[(FetchedCredentialCatalog, BTreeSet<ProviderAccountId>)],
) -> Result<Vec<SourcedCatalogModel>, GrokCredentialCatalogError> {
    let mut union = BTreeMap::<String, SourcedCatalogModel>::new();
    // OAuth 套餐之间仍要求一致；独立 API 目录只合并共同确认的事实
    for (credential, accounts) in fetched
        .iter()
        .filter(|(catalog, _)| catalog.scope.as_str().starts_with("plan:"))
    {
        for model in credential.snapshot.models() {
            let slug = model.request_model().as_str().to_owned();
            match union.entry(slug) {
                Entry::Vacant(entry) => {
                    entry.insert((model.clone(), accounts.clone()));
                }
                Entry::Occupied(mut entry) => {
                    let (existing, sources) = entry.get_mut();
                    if existing != model {
                        return Err(GrokCredentialCatalogError::ConflictingModelFacts);
                    }
                    sources.extend(accounts.iter().cloned());
                }
            }
        }
    }
    for (credential, accounts) in fetched
        .iter()
        .filter(|(catalog, _)| !catalog.scope.as_str().starts_with("plan:"))
    {
        for model in credential.snapshot.models() {
            match union.entry(model.request_model().as_str().to_owned()) {
                Entry::Vacant(entry) => {
                    entry.insert((model.clone(), accounts.clone()));
                }
                Entry::Occupied(mut entry) => {
                    let (existing, sources) = entry.get_mut();
                    existing.merge_independent_catalog(model);
                    sources.extend(accounts.iter().cloned());
                }
            }
        }
    }
    if union.is_empty() {
        return Err(GrokCredentialCatalogError::Upstream);
    }
    Ok(union.into_values().collect())
}
