//! 批量排班校验与已提交配置的发布

use super::{map_store_error, publish_committed};
use crate::{
    model::{
        AdminError, MutationContext,
        account_schedules::{
            ScheduleAccount, ScheduleChange, ScheduleClock, ScheduleItem, ScheduleQuery,
            ScheduleQueryResult,
        },
        provider_credentials::ProviderQuotaRequest,
    },
    ports::{account_schedules::AccountScheduleStore, provider::ProviderAdminRegistry},
};
use futures::{StreamExt, stream};
use gateway_core::{account::ProviderAccountId, routing::ProviderKind, runtime::SnapshotControl};
use std::sync::Arc;

pub struct AccountScheduleService {
    pub(crate) timezone: gateway_core::time::DeploymentTimeZone,
    pub(crate) providers: ProviderAdminRegistry,
    pub(crate) store: Arc<dyn AccountScheduleStore>,
    pub(crate) snapshot: Arc<dyn SnapshotControl>,
}

impl AccountScheduleService {
    pub async fn query(&self, mut query: ScheduleQuery) -> Result<ScheduleQueryResult, AdminError> {
        query.validate()?;
        let clock = query.include_summary.then(|| {
            let clock = ScheduleClock::at(chrono::Utc::now(), self.timezone);
            query.summary_minute.get_or_insert(clock.minute);
            clock
        });
        let mut page = self
            .store
            .query(&query)
            .await
            .map_err(|e| map_store_error(e, "账号排班"))?;
        stream::iter(page.items.iter_mut().filter_map(|item| match item {
            ScheduleItem::Account { account, .. } => Some(account),
            ScheduleItem::Group { .. } => None,
        }))
        .for_each_concurrent(8, |account| self.fill_plan(account))
        .await;
        Ok(ScheduleQueryResult { page, clock })
    }

    async fn fill_plan(&self, account: &mut ScheduleAccount) {
        account.plan_type_display = self
            .providers
            .plan_type_display(&account.provider_kind, account.plan_type.as_deref());
        // 有些套餐名来自上游额度观测，只在目录缺少展示名时读取已保存的快照
        if account.plan_type_display.is_some()
            || !account.has_cached_quota
            || account.authentication_kind == "api_key"
        {
            return;
        }
        let (Ok(kind), Ok(account_id)) = (
            ProviderKind::new(account.provider_kind.clone()),
            ProviderAccountId::new(account.id.clone()),
        ) else {
            return;
        };
        let Ok(provider) = self.providers.require(&kind) else {
            return;
        };
        if let Ok(quota) = provider
            .quota(ProviderQuotaRequest {
                account_id,
                refresh: false,
                rolling_usage: None,
            })
            .await
        {
            account.plan_type_display = self.providers.resolve_account_plan(
                &account.provider_kind,
                &mut account.plan_type,
                Some(&quota),
            );
        }
    }

    pub async fn save(
        &self,
        change: ScheduleChange,
        context: &MutationContext,
    ) -> Result<u64, AdminError> {
        change.validate()?;
        let revision = self
            .store
            .save(change, context)
            .await
            .map_err(|e| map_store_error(e, "账号排班"))?;
        publish_committed(self.snapshot.as_ref(), revision).await?;
        Ok(revision.get())
    }
}
