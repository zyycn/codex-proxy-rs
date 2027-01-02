//! Provider 账号持久化端口

use std::{collections::BTreeMap, time::SystemTime};

use async_trait::async_trait;
use futures::future::BoxFuture;

use crate::error::StoreError;
use crate::identity::ProviderKind;

use super::{
    AccountStateChange, CredentialCasOutcome, CredentialCasUpdate, CredentialRevision,
    LoadedCredential, NewProviderAccount, PlaintextCredential, ProviderAccount, ProviderAccountId,
    ProviderAccountUpdate, ProviderRefreshQuery, QuotaAccessChange, QuotaObservation,
    QuotaObservationTouch, QuotaObservationVersion, QuotaWriteOutcome, RecentRequestSnapshot,
};

/// 快照存储只供启动与后台任务使用，数据面不依赖此端口
pub trait RecentRequestStore: Send + Sync {
    /// 集群写入本机确认的累计数，读回其他实例的合计
    fn shared(&self) -> bool {
        false
    }

    fn load(&self) -> BoxFuture<'_, Result<Option<RecentRequestSnapshot>, StoreError>>;
    fn save<'a>(
        &'a self,
        snapshot: &'a RecentRequestSnapshot,
        ttl: std::time::Duration,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

/// 一个账号最后成功的目录观测；正文由 Provider 解释，归属不能按相同正文合并
#[derive(Clone)]
pub struct AccountCatalogObservation {
    pub account_id: ProviderAccountId,
    pub revision: CredentialRevision,
    pub plan: Option<String>,
    pub etag: Option<String>,
    pub observed_at: std::time::SystemTime,
}

/// 存储提交会话数据后返回的真实版本与写回时的套餐匹配结果
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionDataRevision {
    pub revision: CredentialRevision,
    pub same_plan: bool,
}

/// 管理端按账号读取的一份观测与原始正文
pub type LocalAccountCatalog = (AccountCatalogObservation, bytes::Bytes);

/// 批量恢复时每份不同的正文只传输、解析一次
pub struct StoredAccountCatalog {
    pub accounts: Vec<AccountCatalogObservation>,
    pub document: bytes::Bytes,
}

/// 批量选号只按账号当前凭据和套餐的目录摘要排除候选
pub struct AccountCatalogOmissions {
    pub documents: Vec<[u8; 32]>,
    pub exceptions: Vec<ProviderAccountId>,
    pub as_of: std::time::SystemTime,
}

/// Provider 自行解释预热进度；版本只用于并发领取和观测合并
#[derive(Clone, Default)]
pub struct QuotaWarmupState {
    pub version: u64,
    pub data: serde_json::Map<String, serde_json::Value>,
}

pub struct QuotaWarmupStateUpdate<'a> {
    pub account: &'a ProviderAccount,
    pub expected_version: u64,
    pub expected_quota_observed_at: Option<std::time::SystemTime>,
    pub data: serde_json::Map<String, serde_json::Value>,
}

/// 按输入顺序成功读出的凭据，以及紧接其后的首个单项错误
#[derive(Debug)]
pub struct CredentialBatch {
    pub loaded: Vec<LoadedCredential>,
    pub first_error: Option<StoreError>,
}

impl CredentialBatch {
    /// 要求整批成功的调用方在解码前检查读取结果
    pub fn into_complete(self) -> Result<Vec<LoadedCredential>, StoreError> {
        match self.first_error {
            Some(error) => Err(error),
            None => Ok(self.loaded),
        }
    }
}

/// `provider_accounts` 的数据库中立端口
#[async_trait]
pub trait ProviderAccountStore: Send + Sync {
    fn outbound_policy(&self) -> super::AccountOutboundPolicy {
        super::AccountOutboundPolicy::default()
    }

    /// 只读已开启任意额度桶预热的账号
    async fn list_for_bucket_warmup(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<ProviderAccount>, StoreError> {
        Ok(self
            .list_for_provider(provider, false)
            .await?
            .into_iter()
            .filter(|account| account.quota_settings().has_warmup())
            .collect())
    }

    /// 判断指定上游模型集合在本轮起点后是否已有成功生成
    async fn models_used_since(
        &self,
        _account: &ProviderAccountId,
        _models: &[String],
        _since: SystemTime,
    ) -> Result<bool, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::InvalidData))
    }

    async fn load_quota_warmup_state(
        &self,
        _account: &ProviderAccount,
    ) -> Result<Option<QuotaWarmupState>, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::InvalidData))
    }

    /// 配置、凭据或进度变化均使领取失败，取消或崩溃后不能重放已领取的请求
    async fn compare_and_swap_quota_warmup_state(
        &self,
        _update: QuotaWarmupStateUpdate<'_>,
    ) -> Result<bool, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::InvalidData))
    }

    async fn load_account_catalogs(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<StoredAccountCatalog>, StoreError>;

    /// 读取匹配当前凭据和套餐的本地目录，不改变调度候选
    async fn load_local_catalog(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<LocalAccountCatalog>, StoreError> {
        let groups = self.load_account_catalogs(account.provider()).await?;
        Ok(groups.into_iter().find_map(|group| {
            let observation = group.accounts.into_iter().find(|a| {
                &a.account_id == account.id()
                    && a.revision == account.revision()
                    && a.plan.as_deref() == account.plan_type()
            })?;
            Some((observation, group.document))
        }))
    }

    /// 账号删除或凭据已变化时返回 false，不发布迟到的观测
    async fn save_account_catalog(
        &self,
        observation: &AccountCatalogObservation,
        document: &[u8],
    ) -> Result<bool, StoreError>;

    async fn create_account(&self, account: NewProviderAccount) -> Result<(), StoreError>;

    async fn get_account(
        &self,
        account: &ProviderAccountId,
    ) -> Result<Option<ProviderAccount>, StoreError>;

    /// 按 ID 集合读取当前账号摘要，包含停用账号，跳过已删除账号，不保证返回顺序
    async fn get_accounts(
        &self,
        accounts: &[ProviderAccountId],
    ) -> Result<Vec<ProviderAccount>, StoreError> {
        let mut selected = Vec::with_capacity(accounts.len());
        let mut seen = std::collections::BTreeSet::new();
        for id in accounts {
            if seen.insert(id)
                && let Some(account) = self.get_account(id).await?
            {
                selected.push(account);
            }
        }
        Ok(selected)
    }

    async fn list_accounts(&self) -> Result<Vec<ProviderAccount>, StoreError>;

    /// 额度维护可包含停用账号，请求调度只读取已启用账号
    async fn list_for_provider(
        &self,
        provider: &ProviderKind,
        include_disabled: bool,
    ) -> Result<Vec<ProviderAccount>, StoreError>;

    /// 只读取指定 Provider 冻结范围内的已启用账号，空范围直接返回空池
    async fn list_for_provider_accounts(
        &self,
        provider: &ProviderKind,
        account_ids: &[ProviderAccountId],
    ) -> Result<Vec<ProviderAccount>, StoreError>;

    /// 存储可以下推目录筛选，也可以返回完整候选；调用方始终复核最终账号
    async fn list_catalog_candidates(
        &self,
        provider: &ProviderKind,
        accounts: &[ProviderAccountId],
        _omissions: &AccountCatalogOmissions,
    ) -> Result<Vec<ProviderAccount>, StoreError> {
        self.list_for_provider_accounts(provider, accounts).await
    }

    /// 一次有界查询返回账号事实和 revision-fenced 明文 credential
    async fn list_refresh_candidates(
        &self,
        query: ProviderRefreshQuery,
    ) -> Result<Vec<LoadedCredential>, StoreError>;

    async fn load_credential(
        &self,
        account: &ProviderAccountId,
        expected_revision: CredentialRevision,
    ) -> Result<LoadedCredential, StoreError>;

    /// 按输入顺序读取同一 Provider 已选定的凭据，重复项也独立校验版本
    /// 遇到缺行、归属不符或版本冲突等单项错误即停止，保留此前的快照供调用方按序复核
    /// 无法定位到具体输入的整批故障直接返回 Err
    async fn load_credentials(
        &self,
        provider: &ProviderKind,
        accounts: &[(&ProviderAccountId, CredentialRevision)],
    ) -> Result<CredentialBatch, StoreError> {
        let mut batch = CredentialBatch {
            loaded: Vec::with_capacity(accounts.len()),
            first_error: None,
        };
        for &(id, revision) in accounts {
            let error = match self.load_credential(id, revision).await {
                Ok(row) if row.account.provider() == provider && row.account.id() == id => {
                    batch.loaded.push(row);
                    continue;
                }
                Ok(_) => StoreError::new(crate::error::StoreErrorKind::InvalidData),
                Err(error) => error,
            };
            batch.first_error = Some(error);
            break;
        }
        Ok(batch)
    }

    /// 读取账号当前 credential 及其 revision，不做任何版本比对
    ///
    /// 管理写入必须在临近 CAS 时用它取 fence，而不是携带调用方持有的旧 revision：
    /// 后台刷新随时会推进 revision，用陈旧快照会把正常的恢复操作误判为冲突
    async fn load_current_credential(
        &self,
        account: &ProviderAccountId,
    ) -> Result<LoadedCredential, StoreError>;

    async fn compare_and_swap_credential(
        &self,
        update: CredentialCasUpdate,
    ) -> Result<CredentialCasOutcome, StoreError>;

    /// 仅写回同一凭据的会话数据，不改账号资料和续期计划；同套餐的已确认目录随 CAS 结转
    async fn compare_and_swap_session_data(
        &self,
        _account: &ProviderAccount,
        _credential: PlaintextCredential,
    ) -> Result<Option<SessionDataRevision>, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::Unavailable))
    }

    async fn get_quotas(
        &self,
        accounts: &[ProviderAccountId],
    ) -> Result<Vec<QuotaObservation>, StoreError>;

    /// 查询账号近期已知的计划用卡时间，仅作为额度排序参考
    async fn planned_weekly_resets(
        &self,
        _accounts: &[ProviderAccountId],
    ) -> Result<BTreeMap<ProviderAccountId, SystemTime>, StoreError> {
        Ok(BTreeMap::new())
    }

    /// 后台投影按认证方式筛选已启用账号，只在快照变化时读正文
    async fn list_quota_versions(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<(QuotaObservationVersion, String)>, StoreError> {
        let accounts = self.list_for_provider(provider, false).await?;
        let kinds = accounts
            .iter()
            .map(|a| (a.id(), a.authentication_kind()))
            .collect::<BTreeMap<_, _>>();
        let ids = kinds.keys().copied().cloned().collect::<Vec<_>>();
        Ok(self
            .get_quota_versions(&ids)
            .await?
            .into_iter()
            .filter_map(|version| {
                let kind = kinds.get(&version.account_id)?;
                Some((version, (*kind).to_owned()))
            })
            .collect())
    }

    /// 仅查询快照版本，列表缓存校验不物化额度正文
    async fn get_quota_versions(
        &self,
        accounts: &[ProviderAccountId],
    ) -> Result<Vec<QuotaObservationVersion>, StoreError> {
        Ok(self
            .get_quotas(accounts)
            .await?
            .into_iter()
            .map(|quota| QuotaObservationVersion {
                account_id: quota.account_id,
                credential_revision: quota.expected_revision,
                observed_at: quota.observed_at,
            })
            .collect())
    }

    /// 批量返回在各自额度快照之后有成功生成请求完成的账号
    async fn accounts_used_since_quota(
        &self,
        _snapshots: &[QuotaObservationVersion],
    ) -> Result<Vec<ProviderAccountId>, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::InvalidData))
    }

    async fn compare_and_swap_quota(
        &self,
        observation: QuotaObservation,
    ) -> Result<QuotaWriteOutcome, StoreError>;

    async fn touch_quota_observation(
        &self,
        touch: QuotaObservationTouch,
    ) -> Result<QuotaWriteOutcome, StoreError>;

    async fn apply_quota_access(
        &self,
        change: QuotaAccessChange,
    ) -> Result<QuotaWriteOutcome, StoreError>;

    /// 按请求使用的凭据版本缩短访问令牌有效期，保留在途续期的版本和重试计划
    async fn expire_access_token(
        &self,
        _account: &ProviderAccount,
        _observed_at: std::time::SystemTime,
    ) -> Result<bool, StoreError> {
        Err(StoreError::new(crate::error::StoreErrorKind::InvalidData))
    }

    async fn apply_state_change(&self, change: AccountStateChange) -> Result<(), StoreError>;

    async fn update_account(&self, update: ProviderAccountUpdate) -> Result<(), StoreError>;

    async fn set_enabled(
        &self,
        account: &ProviderAccountId,
        enabled: bool,
    ) -> Result<(), StoreError>;

    async fn delete_account(&self, account: &ProviderAccountId) -> Result<(), StoreError>;
}
