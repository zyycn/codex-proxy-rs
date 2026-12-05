//! 账号排班的事务存储边界

use super::store::AdminStoreResult;
use crate::model::{
    MutationContext, Revision,
    account_schedules::{ScheduleChange, ScheduleList, ScheduleQuery},
};
use async_trait::async_trait;

#[async_trait]
pub trait AccountScheduleStore: Send + Sync {
    async fn query(&self, query: &ScheduleQuery) -> AdminStoreResult<ScheduleList>;
    async fn save(
        &self,
        change: ScheduleChange,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;
}
