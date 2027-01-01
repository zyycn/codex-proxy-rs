//! OpenAI 账号模型目录的聚合、缓存与调度资格

mod client;
mod cookies;
mod daybreak;
mod refresh;

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use gateway_core::account::AccountCatalogObservation;
use gateway_core::account::{
    CredentialRevision, CredentialState, OpaqueProviderData, ProviderAccount, ProviderAccountId,
};
use gateway_core::error::{StoreError, StoreErrorKind};
use gateway_core::provider_ports::{
    ProviderCatalogCacheKey, ProviderCatalogCachePort, ProviderCatalogScope,
    ProviderRuntimePolicyPort,
};
use gateway_core::routing::{ProviderCatalogGeneration, ProviderKind, UpstreamModelId};
use gateway_protocol::request::Daybreak;
use secrecy::ExposeSecret;
use thiserror::Error;
use tokio::sync::Notify;

use uuid::Uuid;

use self::cookies::CatalogWrite;
use super::repository::{CodexCredentialRepository, CredentialRepositoryError};
use crate::profile::CodexWireProfileState;
use crate::transport::{
    CodexBackendClient, CodexCatalogModel, CodexModelCatalogSnapshot, CodexRequestContext,
};

const MAX_RESPONSE_ETAG_BYTES: usize = 256;
const ACCOUNT_CATALOG_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CATALOG_REFRESH_AFTER: Duration = Duration::from_hours(1);
const MAX_ACCOUNT_CATALOG_MODELS: usize = 2_048;
const MODEL_CATALOG_TIMEOUT: Duration = Duration::from_secs(15);

const CATALOG_FAILURE_BACKOFF_BASE: Duration = Duration::from_secs(60);
const CATALOG_FAILURE_BACKOFF_MAX: Duration = Duration::from_hours(1);
const REFRESH_CONCURRENCY: usize = 32;
// 同时到期或导入大量账号时也限制起始速率，不能把连接并发上限当作请求速率上限
const REFRESH_SPACING: Duration = Duration::from_millis(10);
// 小账号池直接在内存复核，避免为少数账号增加数据库联表
const MIN_CATALOG_PUSHDOWN: usize = 128;
const PUBLICATION_BATCH: usize = 128;

/// 同一套餐也可能按账号开放模型，换凭据或套餐后必须重新取证
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CodexCatalogScope {
    account_id: ProviderAccountId,
    revision: CredentialRevision,
    plan: Option<String>,
}

impl CodexCatalogScope {
    #[must_use]
    pub fn for_account(account: &ProviderAccount) -> Self {
        Self {
            account_id: account.id().clone(),
            revision: account.revision(),
            plan: account
                .plan_type()
                .map(str::trim)
                .filter(|plan| !plan.is_empty())
                .map(str::to_ascii_lowercase),
        }
    }

    /// Redis 作用域长度有上限，不直接拼接可变长度的账号与套餐文本
    pub fn cache_scope(&self) -> Result<ProviderCatalogScope, CodexCredentialCatalogError> {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(self.account_id.as_str());
        digest.update([0]);
        digest.update(self.plan.as_deref().unwrap_or_default());
        ProviderCatalogScope::new(format!(
            "account:{}:{}",
            hex::encode(digest.finalize()),
            self.revision.get()
        ))
        .map_err(|_| CodexCredentialCatalogError::Cache)
    }
}

type AccountDaybreakModels = BTreeMap<Daybreak, BTreeSet<String>>;

/// Redis TTL cache 中一条可重建的账号模型目录
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexAccountCatalog {
    scope: ProviderCatalogScope,
    observed_at: DateTime<Utc>,
    models: Vec<String>,
    daybreak: AccountDaybreakModels,
}

impl CodexAccountCatalog {
    #[must_use]
    fn from_content(
        scope: ProviderCatalogScope,
        observed_at: DateTime<Utc>,
        content: &CatalogContent,
    ) -> Self {
        Self {
            scope,
            observed_at,
            models: content.ids.clone(),
            daybreak: content.daybreak.clone(),
        }
    }

    #[must_use]
    pub fn daybreak(&self, model: &str) -> Vec<Daybreak> {
        self.daybreak
            .iter()
            .filter_map(|(tier, ids)| ids.contains(model).then_some(*tier))
            .collect()
    }

    #[must_use]
    pub const fn scope(&self) -> &ProviderCatalogScope {
        &self.scope
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.models
    }
}

pub(super) struct CatalogContent {
    daybreak: AccountDaybreakModels,
    generation_protocol: &'static str,
    models: Vec<CodexCatalogModel>,
    ids: Vec<String>,
    digest: [u8; 32],
}

impl CatalogContent {
    pub(super) fn model(&self, model: &UpstreamModelId) -> Option<&CodexCatalogModel> {
        self.models
            .iter()
            .find(|entry| entry.request_model() == model)
    }

    fn new(snapshot: CodexModelCatalogSnapshot) -> Self {
        use sha2::Digest;
        Self {
            daybreak: snapshot.daybreak,
            generation_protocol: snapshot.generation_protocol,
            digest: sha2::Sha256::digest(&snapshot.document).into(),
            ids: model_ids(&snapshot.models),
            models: snapshot.models,
        }
    }
}

struct AccountEntry {
    observed_at: SystemTime,
    content: Arc<CatalogContent>,
    etag: Option<String>,
    // 目录返回不同版本时，触发这次查询的标记只用于去重
    trigger: CatalogRefreshHints,
    // 响应只确认这份目录的刷新期限，正文观测时间仍用于并发发布和持久化
    etag_confirmed_at: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl AccountEntry {
    fn recognizes_etag(&self, etag: &str) -> bool {
        self.etag.as_deref() == Some(etag) || self.trigger.catalog.as_deref() == Some(etag)
    }

    fn needs_model_refresh(&self, model: &UpstreamModelId, etag: &str) -> bool {
        self.content
            .model(model)
            .is_some_and(|row| row.model_etag() != Some(etag))
            && self.trigger.models.get(model).is_none_or(|tag| tag != etag)
    }

    fn is_fresh(&self, now: SystemTime) -> bool {
        now.duration_since(self.observed_at)
            .is_ok_and(|age| age < CATALOG_REFRESH_AFTER)
            || self.etag_confirmed_at.lock().is_ok_and(|confirmed| {
                confirmed.is_some_and(|at| at.elapsed() < CATALOG_REFRESH_AFTER)
            })
    }
}

type CatalogSource = (Arc<CatalogContent>, Vec<ProviderAccountId>);

type Entries = BTreeMap<CodexCatalogScope, Arc<AccountEntry>>;

#[derive(Clone)]
pub struct CodexCredentialCatalogSnapshot {
    models: Arc<[CodexCatalogModel]>,
    entries: Entries,
    sources: Arc<[CatalogSource]>,
}

impl CodexCredentialCatalogSnapshot {
    fn new(entries: Entries) -> Self {
        let mut models: Vec<CodexCatalogModel> = Vec::new();
        let mut indices = BTreeMap::<&str, usize>::new();
        let mut sources = BTreeMap::<_, (Arc<CatalogContent>, Vec<ProviderAccountId>)>::new();
        for (scope, entry) in &entries {
            let (_, members) = sources
                .entry(entry.content.digest)
                .or_insert_with(|| (entry.content.clone(), Vec::new()));
            members.push(scope.account_id.clone());
            if members.len() > 1 {
                continue;
            }
            for model in &entry.content.models {
                match indices.entry(model.request_model().as_str()) {
                    Entry::Vacant(slot) => {
                        slot.insert(models.len());
                        models.push(model.clone());
                    }
                    Entry::Occupied(slot)
                        if model.document().protocol() == "codex"
                            && models[*slot.get()].document().protocol() != "codex" =>
                    {
                        models[*slot.get()] = model.clone()
                    }
                    _ => {}
                }
            }
        }
        Self {
            models: models.into(),
            entries,
            sources: sources.into_values().collect(),
        }
    }

    #[must_use]
    pub fn models(&self) -> &[CodexCatalogModel] {
        &self.models
    }

    pub(super) fn excludes(&self, account: &ProviderAccount, model: &str, now: SystemTime) -> bool {
        self.entries
            .get(&CodexCatalogScope::for_account(account))
            .is_some_and(|e| e.observed_at <= now && !e.content.ids.iter().any(|id| id == model))
    }

    pub fn account_models(&self, account: &ProviderAccount) -> Option<&[String]> {
        self.entries
            .get(&CodexCatalogScope::for_account(account))
            .map(|e| e.content.ids.as_slice())
    }

    pub(super) fn account_content(&self, account: &ProviderAccount) -> Option<Arc<CatalogContent>> {
        self.entries
            .get(&CodexCatalogScope::for_account(account))
            .map(|entry| entry.content.clone())
    }

    #[must_use]
    pub fn model_catalog_accounts(&self) -> BTreeMap<&str, BTreeSet<ProviderAccountId>> {
        let mut accounts = BTreeMap::<&str, BTreeSet<ProviderAccountId>>::new();
        for (scope, entry) in &self.entries {
            for model in &entry.content.ids {
                accounts
                    .entry(model.as_str())
                    .or_default()
                    .insert(scope.account_id.clone());
            }
        }
        accounts
    }
}

impl fmt::Debug for CodexCredentialCatalogSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredentialCatalogSnapshot")
            .field("model_count", &self.models.len())
            .field("scope_count", &self.entries.len())
            .finish()
    }
}

#[derive(Debug, Clone, Error)]
pub enum CodexCredentialCatalogError {
    #[error("Codex model catalog has no eligible account")]
    NoEligibleCredential,
    #[error(transparent)]
    Credential(#[from] CredentialRepositoryError),
    #[error("Codex model catalog upstream query failed: {detail}")]
    Upstream { detail: String },
    #[error("Codex model catalog storage is unavailable")]
    Store(#[from] StoreError),
    #[error("Codex model catalog cache is unavailable")]
    Cache,
    #[error("Codex model catalog ETag is invalid")]
    InvalidEtag,
    #[error("Codex model catalog changed during refresh")]
    ConcurrentUpdate,
    #[error("no local model catalog is available for this account")]
    NoLocalCatalog,
    #[error("Codex model catalog client profile is unavailable")]
    Profile(#[source] gateway_core::error::ErrorSource),
}

impl CodexCredentialCatalogError {
    fn is_account_failure(&self) -> bool {
        matches!(
            self,
            Self::Upstream { .. }
                | Self::Credential(CredentialRepositoryError::InvalidCredentialData(_))
        )
    }
}

#[derive(Clone, Default)]
struct CatalogRefreshHints {
    catalog: Option<String>,
    // 只登记当前目录已有的模型，每个模型保留最近一个待核对的版本
    models: BTreeMap<UpstreamModelId, String>,
}

impl CatalogRefreshHints {
    fn is_empty(&self) -> bool {
        self.catalog.is_none() && self.models.is_empty()
    }
}

#[derive(Default)]
struct AccountCatalogRefresh {
    hints: CatalogRefreshHints,
    retry: Option<CatalogRetry>,
}

struct CatalogRetry {
    at: tokio::time::Instant,
    delay: Duration,
}

#[derive(Clone, Copy)]
enum CatalogFetchMode {
    Discovery,
    Recovery,
}

#[derive(Default)]
struct CatalogCacheState {
    restored_at: Option<tokio::time::Instant>,
    revision: u64,
    generation: u64,
    snapshot: Option<Arc<CodexCredentialCatalogSnapshot>>,
    refreshes: BTreeMap<CodexCatalogScope, AccountCatalogRefresh>,
    pending_writes: BTreeMap<CodexCatalogScope, cookies::PendingWrites>,
    cookie_updates: BTreeMap<CodexCatalogScope, tokio::sync::watch::Receiver<()>>,
}

#[derive(Clone)]
pub struct CodexCredentialCatalogService {
    repository: CodexCredentialRepository,
    profile: CodexWireProfileState,
    http: reqwest::Client,
    base_url: String,
    account_catalog_cache: Arc<dyn ProviderCatalogCachePort>,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    cache: Arc<RwLock<CatalogCacheState>>,
    refresh_notification: Arc<Notify>,
    retry_changed: Arc<Notify>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    publication: Arc<std::sync::Mutex<()>>,
}

impl CodexCredentialCatalogService {
    pub fn new(
        repository: CodexCredentialRepository,
        profile: CodexWireProfileState,
        http: reqwest::Client,
        base_url: String,
        account_catalog_cache: Arc<dyn ProviderCatalogCachePort>,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    ) -> Self {
        Self {
            repository,
            profile,
            http,
            base_url,
            account_catalog_cache,
            runtime_policy,
            cache: Arc::new(RwLock::new(CatalogCacheState::default())),
            refresh_notification: Arc::new(Notify::new()),
            retry_changed: Arc::new(Notify::new()),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            publication: Default::default(),
        }
    }

    /// 每轮发现冻结一次全局画像，使目录的版本参数与请求头使用同一身份
    async fn discovery_client(&self) -> Result<CodexBackendClient, CodexCredentialCatalogError> {
        let profile = self
            .profile
            .resolve_global_request_profile(self.runtime_policy.as_ref())
            .await
            .map_err(CodexCredentialCatalogError::Profile)?;
        let client = CodexBackendClient::new_with_policy(
            self.http.clone(),
            self.base_url.clone(),
            self.profile.clone(),
            self.repository.store().outbound_policy(),
        );
        Ok(client.with_request_profile(profile))
    }

    #[must_use]
    pub fn catalog_generation(&self) -> ProviderCatalogGeneration {
        let cache = self
            .cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ProviderCatalogGeneration::new(cache.generation)
    }

    pub fn cached(
        &self,
    ) -> Result<Option<Arc<CodexCredentialCatalogSnapshot>>, CodexCredentialCatalogError> {
        Ok(self
            .cache
            .read()
            .map_err(|_| CodexCredentialCatalogError::Cache)?
            .snapshot
            .as_ref()
            .cloned())
    }

    /// 读取账号当前凭据对应的模型目录；不触发网络
    pub fn cached_account_models(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<Vec<String>>, CodexCredentialCatalogError> {
        let Some(snapshot) = self.cached()? else {
            return Ok(None);
        };
        Ok(snapshot.account_models(account).map(<[String]>::to_vec))
    }

    /// 大池中相同正文只传递一个摘要；存储只跳过有当前账号证据的来源
    pub(super) fn omissions(
        &self,
        model: &str,
        ids: &[ProviderAccountId],
        exempt: impl Fn(&ProviderAccountId) -> bool,
    ) -> Option<gateway_core::account::AccountCatalogOmissions> {
        if ids.len() < MIN_CATALOG_PUSHDOWN {
            return None;
        }
        let snapshot = self.cached().ok()??;
        let documents = snapshot
            .sources
            .iter()
            .filter(|(c, _)| !c.ids.iter().any(|id| id == model))
            .map(|(c, _)| c.digest)
            .collect::<Vec<_>>();
        if documents.is_empty() {
            return None;
        }
        Some(gateway_core::account::AccountCatalogOmissions {
            documents,
            exceptions: ids.iter().filter(|id| exempt(id)).cloned().collect(),
            as_of: SystemTime::now(),
        })
    }

    /// 优先读取账号目录缓存；缺失时只查询该账号
    pub async fn cached_or_refresh_account_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<CodexAccountCatalog, CodexCredentialCatalogError> {
        if let Some(catalog) = self.read_account_catalog(account).await? {
            return Ok(catalog);
        }
        if !account.outbound_allowed() {
            let (snapshot, observed_at) = self.local_account_catalog(account).await?;
            return Ok(CodexAccountCatalog {
                scope: CodexCatalogScope::for_account(account).cache_scope()?,
                observed_at: observed_at.into(),
                models: model_ids(&snapshot.models),
                daybreak: snapshot.daybreak,
            });
        }
        self.query_account_catalog(account.id(), CatalogFetchMode::Discovery)
            .await
    }

    /// 实时刷新指定账号的模型集合，包括管理员显式查询的停用账号
    pub async fn refresh_account_catalog(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<CodexAccountCatalog, CodexCredentialCatalogError> {
        self.query_account_catalog(account_id, CatalogFetchMode::Recovery)
            .await
    }

    async fn query_account_catalog(
        &self,
        account_id: &ProviderAccountId,
        mode: CatalogFetchMode,
    ) -> Result<CodexAccountCatalog, CodexCredentialCatalogError> {
        let account = self
            .repository
            .store()
            .get_account(account_id)
            .await
            .map_err(CredentialRepositoryError::from)?
            .filter(|account| account.provider().as_str() == "openai")
            .ok_or(CodexCredentialCatalogError::NoEligibleCredential)?;
        // 手动刷新直接读取账号，也须等当前 Cookie 版本发布后再写同一作用域
        self.snapshot_after_cookies(std::slice::from_ref(&account))
            .await?;
        let scope = CodexCatalogScope::for_account(&account);
        let client = self.discovery_client().await?;
        let revision = self.state_revision()?;
        let (catalog, write, entry) = self
            .fetch_observation(
                &client,
                &account,
                &scope,
                CatalogRefreshHints::default(),
                mode,
            )
            .await?;
        if eligible_catalog_account(&account, SystemTime::now())
            && let Err(error) = self.merge_observations(revision, vec![(write, entry)])
        {
            if !matches!(error, CodexCredentialCatalogError::ConcurrentUpdate) {
                return Err(error);
            }
            self.schedule_refresh();
        }
        Ok(catalog)
    }

    async fn fetch_observation<'a>(
        &'a self,
        client: &CodexBackendClient,
        account: &ProviderAccount,
        scope: &CodexCatalogScope,
        mut trigger: CatalogRefreshHints,
        mode: CatalogFetchMode,
    ) -> Result<(CodexAccountCatalog, CatalogWrite<'a>, AccountEntry), CodexCredentialCatalogError>
    {
        let observed_at = SystemTime::now();
        let mut fetched = self.fetch_account_models(client, account, mode).await?;
        // 仅整份目录的提示可在上游省略 ETag 时作为目录版本
        let etag = fetched.etag.take().or_else(|| trigger.catalog.take());
        let observed = AccountCatalogObservation {
            account_id: account.id().clone(),
            revision: account.revision(),
            plan: account.plan_type().map(str::to_owned),
            observed_at,
            etag,
        };
        let write = CatalogWrite::begin(self, scope)?;
        if !self
            .repository
            .store()
            .save_account_catalog(&observed, &fetched.document)
            .await?
        {
            return Err(CodexCredentialCatalogError::ConcurrentUpdate);
        }
        let content = Arc::new(CatalogContent::new(fetched));
        // Redis 仅为管理端短期缓存，失败不能撤销已持久化的目录
        let catalog =
            CodexAccountCatalog::from_content(scope.cache_scope()?, observed_at.into(), &content);
        if let Err(error) = self.replace_account_catalog(&catalog).await {
            tracing::warn!(%error,"OpenAI account catalog cache write failed");
        }
        Ok((
            catalog,
            write,
            AccountEntry {
                observed_at,
                content,
                trigger,
                etag: observed.etag,
                etag_confirmed_at: Default::default(),
            },
        ))
    }

    // 管理端只读原始观测，不把暂停账号重新发布到共享目录
    async fn local_account_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<(CodexModelCatalogSnapshot, SystemTime), CodexCredentialCatalogError> {
        let (observation, document) = self
            .repository
            .store()
            .load_local_catalog(account)
            .await?
            .ok_or(CodexCredentialCatalogError::NoLocalCatalog)?;
        let snapshot = CodexModelCatalogSnapshot::restore(&document)
            .map_err(|error| StoreError::caused_by(StoreErrorKind::InvalidData, error))?;
        Ok((snapshot, observation.observed_at))
    }

    /// 读取目标账号的原生目录条目，供管理端按账号导出目录文件使用
    ///
    /// 允许出站时按账号请求上游，暂停期间仅读取该账号的本地目录
    /// 返回顺序沿用上游目录顺序，条目内容保持上游原样，不做别名改写或字段裁剪
    pub async fn account_catalog_documents(
        &self,
        account: &ProviderAccount,
    ) -> Result<(Vec<CodexCatalogModel>, SystemTime), CodexCredentialCatalogError> {
        if !account.outbound_allowed() {
            let (snapshot, observed_at) = self.local_account_catalog(account).await?;
            return Ok((snapshot.models, observed_at));
        }
        let client = self.discovery_client().await?;
        let fetched = self
            .fetch_account_models(&client, account, CatalogFetchMode::Discovery)
            .await?;
        if fetched.models.is_empty() {
            return Err(CodexCredentialCatalogError::NoEligibleCredential);
        }
        Ok((fetched.models, SystemTime::now()))
    }

    /// 读取当前账号的目录缓存，不触发上游请求
    pub async fn read_account_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<CodexAccountCatalog>, CodexCredentialCatalogError> {
        let scope = CodexCatalogScope::for_account(account);
        let key = scope.cache_scope()?;
        if let Some(snapshot) = self
            .snapshot_after_cookies(std::slice::from_ref(account))
            .await?
            && let Some(entry) = snapshot.entries.get(&scope)
        {
            return Ok(Some(CodexAccountCatalog::from_content(
                key,
                entry.observed_at.into(),
                &entry.content,
            )));
        }
        self.read_cached_catalog(&key).await
    }

    async fn replace_account_catalog(
        &self,
        catalog: &CodexAccountCatalog,
    ) -> Result<(), CodexCredentialCatalogError> {
        let key = self.account_catalog_key(catalog.scope())?;
        let document = encode_account_catalog(catalog);
        self.account_catalog_cache
            .replace(&key, &document, ACCOUNT_CATALOG_CACHE_TTL)
            .await
            .map_err(|_| CodexCredentialCatalogError::Cache)
    }

    async fn read_cached_catalog(
        &self,
        scope: &ProviderCatalogScope,
    ) -> Result<Option<CodexAccountCatalog>, CodexCredentialCatalogError> {
        let key = self.account_catalog_key(scope)?;
        self.account_catalog_cache
            .read(&key)
            .await
            .map_err(|_| CodexCredentialCatalogError::Cache)?
            .map(|document| decode_account_catalog(scope, document))
            .transpose()
    }

    fn account_catalog_key(
        &self,
        scope: &ProviderCatalogScope,
    ) -> Result<ProviderCatalogCacheKey, CodexCredentialCatalogError> {
        let provider_kind =
            ProviderKind::new("openai").map_err(|_| CodexCredentialCatalogError::Cache)?;
        Ok(ProviderCatalogCacheKey::new(provider_kind, scope.clone()))
    }

    async fn fetch_account_models(
        &self,
        client: &CodexBackendClient,
        account: &ProviderAccount,
        mode: CatalogFetchMode,
    ) -> Result<CodexModelCatalogSnapshot, CodexCredentialCatalogError> {
        let deadline = tokio::time::Instant::now() + MODEL_CATALOG_TIMEOUT;
        let credential =
            tokio::time::timeout_at(deadline, self.repository.load_runtime_credential(account))
                .await
                .map_err(|error| {
                    CredentialRepositoryError::Store(StoreError::caused_by(
                        StoreErrorKind::Unavailable,
                        error,
                    ))
                })??;
        let request_id = format!("catalog_{}", Uuid::now_v7().simple());
        let authorization = credential
            .authentication
            .authorization_header()
            .map_err(CredentialRepositoryError::from)?;
        let mut client = credential
            .authentication
            .model_client_for_account(client, account)
            .map_err(|error| CodexCredentialCatalogError::Upstream {
                detail: error.to_string(),
            })?;
        if let super::CodexRuntimeAuthentication::ApiKey(auth) = &credential.authentication
            && auth.configuration.protocol == super::ApiKeyProtocol::Messages
        {
            client = client.with_messages_api_base_url(&auth.configuration.base_url);
        }
        let fetch = client.fetch_models_with_context(
            CodexRequestContext::auxiliary(
                authorization.expose_secret(),
                account.upstream_account_id(),
                &request_id,
                None,
            ),
            None,
        );
        match mode {
            CatalogFetchMode::Discovery => {
                tokio::time::timeout_at(deadline, fetch)
                    .await
                    .map_err(|_| CodexCredentialCatalogError::Upstream {
                        detail: "model catalog timed out".to_owned(),
                    })?
            }
            CatalogFetchMode::Recovery => fetch.await,
        }
        .map_err(|error| CodexCredentialCatalogError::Upstream {
            detail: error.to_string(),
        })
    }
}

fn model_ids(models: &[CodexCatalogModel]) -> Vec<String> {
    models
        .iter()
        .map(|model| model.request_model().as_str().to_owned())
        .collect()
}

fn encode_account_catalog(catalog: &CodexAccountCatalog) -> OpaqueProviderData {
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
    document.insert(
        "models".to_owned(),
        serde_json::Value::Array(
            catalog
                .models()
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        ),
    );
    if !catalog.daybreak.is_empty() {
        document.insert("daybreak".to_owned(), serde_json::json!(catalog.daybreak));
    }
    OpaqueProviderData::new(document)
}

fn decode_account_catalog(
    scope: &ProviderCatalogScope,
    document: OpaqueProviderData,
) -> Result<CodexAccountCatalog, CodexCredentialCatalogError> {
    let mut fields = document.into_inner();
    if fields.remove("version").and_then(|value| value.as_u64()) != Some(1) {
        return Err(CodexCredentialCatalogError::Cache);
    }
    if fields
        .remove("scope")
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .as_deref()
        != Some(scope.as_str())
    {
        return Err(CodexCredentialCatalogError::Cache);
    }
    let observed_at = fields
        .remove("observedAt")
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
        .map(|value| value.with_timezone(&Utc))
        .ok_or(CodexCredentialCatalogError::Cache)?;
    let values = fields
        .remove("models")
        .and_then(|value| value.as_array().cloned())
        .filter(|models| !models.is_empty() && models.len() <= MAX_ACCOUNT_CATALOG_MODELS)
        .ok_or(CodexCredentialCatalogError::Cache)?;
    // 旧缓存只记录模型 ID，缺少档位时不推断任何资格
    let daybreak: AccountDaybreakModels = fields
        .remove("daybreak")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| CodexCredentialCatalogError::Cache)?
        .unwrap_or_default();
    if !fields.is_empty() {
        return Err(CodexCredentialCatalogError::Cache);
    }
    let mut seen = BTreeSet::new();
    let mut models = Vec::with_capacity(values.len());
    for value in values {
        let value = value
            .as_str()
            .map(ToOwned::to_owned)
            .ok_or(CodexCredentialCatalogError::Cache)?;
        let model = UpstreamModelId::new(value).map_err(|_| CodexCredentialCatalogError::Cache)?;
        if !seen.insert(model.as_str().to_owned()) {
            return Err(CodexCredentialCatalogError::Cache);
        }
        models.push(model.as_str().to_owned());
    }
    if daybreak.values().any(|ids| !ids.is_subset(&seen)) {
        return Err(CodexCredentialCatalogError::Cache);
    }
    Ok(CodexAccountCatalog {
        scope: scope.clone(),
        observed_at,
        models,
        daybreak,
    })
}

fn validate_response_etag(etag: &str) -> Result<(), CodexCredentialCatalogError> {
    if etag.is_empty() || etag.len() > MAX_RESPONSE_ETAG_BYTES || etag.chars().any(char::is_control)
    {
        return Err(CodexCredentialCatalogError::InvalidEtag);
    }
    Ok(())
}

fn eligible_catalog_account(account: &ProviderAccount, now: SystemTime) -> bool {
    account.enabled()
        && account
            .access_token_expires_at()
            .is_none_or(|expires_at| expires_at > now)
        && matches!(
            account.credential_state(),
            CredentialState::Unknown | CredentialState::Ready
        )
}
