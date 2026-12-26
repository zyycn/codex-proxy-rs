//! 自动重置卡计划的持久化端口，配置变更沿用管理事务与审计

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::store::AdminStoreResult;
use crate::model::{MutationContext, reset_credit_automation::ResetCreditAutomation};

/// 同一账号的重置卡操作权，取消或结束用例即释放
#[async_trait]
pub trait ResetCreditGuard: Send {
    /// 发送不可逆消费前再次确认仍持有操作权，失效后不得重新获取并继续旧命令
    async fn check(&mut self) -> AdminStoreResult<()>;
}

#[async_trait]
pub trait ResetCreditAutomationStore: Send + Sync {
    /// 手动消费与自动任务共享同一账号的操作权，已被占用时立即返回 None
    async fn try_lock_reset_credit(
        &self,
        account_id: &str,
    ) -> AdminStoreResult<Option<Box<dyn ResetCreditGuard>>>;

    async fn reset_credit_automation(
        &self,
        account_id: &str,
    ) -> AdminStoreResult<Option<ResetCreditAutomation>>;

    /// 只读取到期的本地计划，按到期时间稳定排序
    async fn due_reset_credit_automations(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> AdminStoreResult<Vec<String>>;

    /// 按 record.revision 比较写入，成功返回新版本；配置变更传入审计上下文
    async fn save_reset_credit_automation(
        &self,
        record: &ResetCreditAutomation,
        context: Option<&MutationContext>,
    ) -> AdminStoreResult<u64>;
}
