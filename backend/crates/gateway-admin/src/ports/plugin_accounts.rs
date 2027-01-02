//! 插件宿主访问账号权威所需的窄端口

use async_trait::async_trait;
use gateway_core::account::ProviderAccountId;

use crate::model::{
    AdminError, MutationContext,
    problem::PluginError,
    provider_credentials::{
        PluginAccountCredential, PluginAccountListQuery, PluginAccountPage,
        PluginAccountSaveResult, PreparedPluginAccountSave,
    },
};

/// Runtime 只取得账号读写用例，不接触 Store、SQL 或完整管理服务集合
#[async_trait]
pub trait PluginAccountAccess: Send + Sync {
    async fn list(&self, query: PluginAccountListQuery) -> Result<PluginAccountPage, AdminError>;

    async fn get_runtime(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<crate::model::accounts::AccountRecord, AdminError>;

    async fn get_credential(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<PluginAccountCredential, AdminError>;

    /// 只读 Provider 已有额度观测；实现不得主动刷新上游或附加用量预测
    async fn get_quota(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<crate::model::provider_credentials::ProviderQuota, AdminError> {
        Err(PluginError::QuotaUnavailable.into())
    }

    async fn quota_history(
        &self,
        account: &ProviderAccountId,
        query: crate::model::quota_history::QuotaHistoryQuery,
    ) -> Result<crate::model::quota_history::QuotaHistoryPage, AdminError>;

    /// 通过 Provider 原生管理路径刷新额度；不向插件暴露凭据或执行额度重置
    async fn refresh_quota(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<crate::model::provider_credentials::ProviderQuota, AdminError> {
        Err(PluginError::QuotaRefreshUnavailable.into())
    }

    async fn save(
        &self,
        command: PreparedPluginAccountSave,
        context: &MutationContext,
    ) -> Result<PluginAccountSaveResult, AdminError>;
}
