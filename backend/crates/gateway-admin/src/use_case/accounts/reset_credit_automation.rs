//! 重置卡查询、消费与自动使用排程，统一账号锁、持久幂等键和重试编排

use super::*;

use crate::model::{MutationActor, reset_credit_automation::*, settings::RuntimeSettingsValues};
use crate::ports::reset_credit_automation::ResetCreditGuard;
use chrono::{DateTime, Utc};
use gateway_core::time::DeploymentTimeZone;
use rand_core::{OsRng, RngCore as _};

pub(super) fn map_automation_store_error(
    error: crate::ports::store::AdminStoreError,
) -> AdminError {
    map_store_error(error, "reset-credit automation")
}

#[derive(Clone, Copy)]
enum Trigger {
    Expiry {
        lead: u32,
        max_remaining: Option<u32>,
    },
    Weekly {
        max_remaining: u32,
        expiry_lead: Option<u32>,
    },
}

impl Trigger {
    fn from_settings(settings: &RuntimeSettingsValues) -> Self {
        if settings.reset_credit_on_low_weekly_quota {
            Self::Weekly {
                expiry_lead: settings
                    .reset_credit_also_on_expiry
                    .then_some(settings.reset_credit_lead_minutes),
                max_remaining: settings
                    .reset_credit_max_weekly_remaining_percent
                    .unwrap_or(0),
            }
        } else {
            Self::Expiry {
                lead: settings.reset_credit_lead_minutes,
                max_remaining: settings.reset_credit_max_weekly_remaining_percent,
            }
        }
    }

    fn weekly_trigger(self) -> Option<u32> {
        match self {
            Self::Expiry { .. } => None,
            Self::Weekly { max_remaining, .. } => Some(max_remaining),
        }
    }

    fn needs_weekly_observation(self, state: &ResetCreditAutomationState) -> bool {
        state.awaiting_weekly_recovery_since.is_some()
            || (self.weekly_trigger().is_some() && !state.credits.is_empty())
    }

    fn expiry_lead(self) -> Option<u32> {
        match self {
            Self::Expiry { lead, .. } => Some(lead),
            Self::Weekly { expiry_lead, .. } => expiry_lead,
        }
    }

    fn quota_limit(self, expiry_due: bool) -> Option<u32> {
        match self {
            Self::Expiry { max_remaining, .. } => max_remaining,
            // 组合模式的临期条件独立生效，周额度上限只控制提前使用
            Self::Weekly { .. } if expiry_due => None,
            Self::Weekly { max_remaining, .. } => Some(max_remaining),
        }
    }

    fn eligible(self, remaining: f64, limit: u32) -> bool {
        // 周额度模式即使配置 100% 也不消耗卡片重置满额窗口
        match self {
            Self::Expiry { .. } => remaining <= f64::from(limit),
            Self::Weekly { .. } => weekly_low(remaining, limit),
        }
    }

    fn expiry_due(self, account_id: &str, credit: &PlannedResetCredit, now: DateTime<Utc>) -> bool {
        self.expiry_lead()
            .is_some_and(|lead| credit.consume_at(account_id, lead) <= now)
    }

    // 切换到混合触发或增大提前量后，临期用卡只跳过周额度检查造成的等待
    fn expiry_overrides_retry(self, state: &ResetCreditAutomationState) -> bool {
        matches!(
            self,
            Self::Weekly {
                expiry_lead: Some(_),
                ..
            }
        ) && state.pending.is_none()
            && matches!(
                state.last_result.as_deref(),
                Some("weekly_quota_above_threshold" | "weekly_quota_unavailable")
            )
    }
}

impl DefaultAccountsService {
    pub(super) async fn try_reset_credit_lock(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Option<Box<dyn ResetCreditGuard>>, AdminError> {
        self.accounts
            .try_lock_reset_credit(account_id.as_str())
            .await
            .map_err(map_automation_store_error)
    }

    pub(super) async fn reset_credit_lock(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Box<dyn ResetCreditGuard>, AdminError> {
        self.try_reset_credit_lock(account_id)
            .await?
            .ok_or_else(|| AdminError::conflict("该账号正在处理重置卡，请稍后刷新"))
    }

    pub(super) async fn reset_credits_upstream(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<ProviderResetCredits, AdminError> {
        let (_, provider) = self.outbound_provider_for_account(&account_id).await?;
        match provider.reset_credits(&account_id).await {
            Ok(credits) => Ok(credits),
            Err(error)
                if error.kind()
                    == crate::ports::provider::ProviderAdminErrorKind::CredentialRefreshRequired =>
            {
                self.refresh(context, account_id.clone()).await?;
                let (_, provider) = self.outbound_provider_for_account(&account_id).await?;
                provider
                    .reset_credits(&account_id)
                    .await
                    .map_err(map_reset_credits_error_after_refresh)
            }
            Err(error) => Err(map_provider_error(error, "provider reset credits")),
        }
    }

    pub(super) async fn consume_reset_credit_upstream(
        &self,
        context: &MutationContext,
        command: ConsumeProviderResetCredit,
        guard: &mut dyn ResetCreditGuard,
    ) -> Result<ProviderResetCreditResult, AdminError> {
        let account_id = command.account_id.clone();
        let (_, provider) = self.outbound_provider_for_account(&account_id).await?;
        guard.check().await.map_err(map_automation_store_error)?;
        match provider.consume_reset_credit(command.clone()).await {
            Ok(result) => Ok(result),
            Err(error)
                if error.kind()
                    == crate::ports::provider::ProviderAdminErrorKind::CredentialRefreshRequired =>
            {
                self.refresh(context, account_id.clone()).await?;
                let (_, provider) = self.outbound_provider_for_account(&account_id).await?;
                guard.check().await.map_err(map_automation_store_error)?;
                provider
                    .consume_reset_credit(command)
                    .await
                    .map_err(map_reset_credits_error_after_refresh)
            }
            Err(error) => Err(map_provider_error(error, "provider reset-credit consume")),
        }
    }
}

impl DefaultAccountsService {
    async fn automation_settings(
        &self,
    ) -> Result<crate::model::settings::RuntimeSettingsValues, AdminError> {
        Ok(self
            .settings
            .load_runtime_settings()
            .await
            .map_err(|e| map_store_error(e, "runtime settings"))?
            .values)
    }

    pub(super) async fn automation_status(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ResetCreditAutomationStatus, AdminError> {
        self.require_reset_credit_automation(account_id).await?;
        let settings = self.automation_settings().await?;
        let lead_minutes = settings.reset_credit_lead_minutes;
        let trigger = Trigger::from_settings(&settings);
        let weekly_trigger_remaining_percent = trigger.weekly_trigger();
        let record = self
            .accounts
            .reset_credit_automation(account_id.as_str())
            .await
            .map_err(map_automation_store_error)?;
        Ok(ResetCreditAutomationStatus {
            enabled: record.as_ref().is_some_and(|r| r.enabled),
            lead_minutes,
            also_on_expiry: settings.reset_credit_also_on_expiry,
            weekly_trigger_remaining_percent,
            next_discovery_at: record
                .as_ref()
                .filter(|r| r.enabled)
                .map(|r| r.state.next_discovery_at),
            next_consume_at: record
                .as_ref()
                .filter(|r| r.enabled && trigger.expiry_lead().is_some())
                .and_then(|r| {
                    r.state
                        .next_consumption(&r.account_id, lead_minutes)
                        .or_else(|| {
                            r.state.pending.as_ref().map(|pending| {
                                pending.credit.consume_at(&r.account_id, lead_minutes)
                            })
                        })
                        .map(|due| {
                            r.state
                                .retry_at
                                .filter(|_| !trigger.expiry_overrides_retry(&r.state))
                                .map_or(due, |retry| due.max(retry))
                        })
                }),
            last_result: record.and_then(|r| {
                if r.state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.credit.expires_at <= Utc::now())
                {
                    Some("expired_unknown".to_owned())
                } else if r.enabled
                    && weekly_trigger_remaining_percent.is_some()
                    && r.state.awaiting_weekly_recovery_since.is_some()
                    && matches!(
                        r.state.last_result.as_deref(),
                        Some("reset" | "already_redeemed")
                    )
                {
                    Some("awaiting_weekly_recovery".to_owned())
                } else {
                    r.state.last_result
                }
            }),
        })
    }

    async fn require_reset_credit_automation(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<bool, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        let capabilities =
            provider.account_capabilities(account_id, &stored.account.authentication_kind);
        if !capabilities.reset_credits || !capabilities.consume_reset_credit {
            return Err(AdminError::invalid("当前账号不支持自动重置卡"));
        }
        Ok(stored.account.enabled)
    }

    pub(super) async fn configure_automation(
        &self,
        context: &MutationContext,
        account_id: &ProviderAccountId,
        enabled: bool,
    ) -> Result<ResetCreditAutomationStatus, AdminError> {
        let _guard = self.reset_credit_lock(account_id).await?;
        self.require_reset_credit_automation(account_id).await?;
        let now = Utc::now();
        let mut record = self
            .accounts
            .reset_credit_automation(account_id.as_str())
            .await
            .map_err(map_automation_store_error)?
            .unwrap_or_else(|| ResetCreditAutomation {
                account_id: account_id.as_str().to_owned(),
                enabled: false,
                revision: 0,
                next_run_at: now,
                state: ResetCreditAutomationState {
                    next_weekly_check_at: None,
                    awaiting_weekly_recovery_since: None,
                    next_discovery_at: now,
                    credits: vec![],
                    pending: None,
                    retry_at: None,
                    failures: 0,
                    last_result: None,
                },
            });
        if record.enabled != enabled {
            record.enabled = enabled;
            // 首次开启错开一分钟；重新开启保留已知到期时间及未决幂等键
            if enabled && record.revision == 0 {
                record.state.next_discovery_at =
                    now + chrono::Duration::seconds(i64::from(OsRng.next_u32() % 60));
            }
            let trigger = Trigger::from_settings(&self.automation_settings().await?);
            reschedule(&mut record, trigger, now);
            self.save_automation(&mut record, Some(context)).await?;
            let settings = self
                .settings
                .load_runtime_settings()
                .await
                .map_err(|e| map_store_error(e, "runtime settings"))?;
            publish_committed(self.snapshot.as_ref(), settings.config_revision).await?;
        }
        self.automation_status(account_id).await
    }

    async fn save_automation(
        &self,
        record: &mut ResetCreditAutomation,
        context: Option<&MutationContext>,
    ) -> Result<(), AdminError> {
        record.revision = self
            .accounts
            .save_reset_credit_automation(record, context)
            .await
            .map_err(map_automation_store_error)?;
        Ok(())
    }

    fn observe_reset_credits(
        &self,
        record: &mut ResetCreditAutomation,
        credits: &ProviderResetCredits,
        now: DateTime<Utc>,
    ) -> Result<(), AdminError> {
        record.state.credits = credits
            .credits
            .iter()
            .filter(|credit| credit.status.as_deref() == Some("available"))
            .filter_map(|credit| {
                credit
                    .expires_at
                    .filter(|expiry| *expiry > now)
                    .map(|expires_at| PlannedResetCredit {
                        id: credit.id.clone(),
                        expires_at,
                    })
            })
            .collect();
        record.state.credits.sort_by_key(|credit| credit.expires_at);
        record.state.credits.dedup_by(|a, b| a.id == b.id);
        if record.state.next_discovery_at <= now
            || self
                .timezone
                .local(record.state.next_discovery_at)
                .date_naive()
                == self.timezone.local(now).date_naive()
        {
            record.state.next_discovery_at =
                next_discovery(now, self.timezone, OsRng.next_u64())
                    .ok_or_else(|| AdminError::internal("无法计算重置卡发现时间"))?;
        }
        if record.state.pending.is_none() {
            record.state.retry_at = None;
            record.state.failures = 0;
        }
        Ok(())
    }

    pub(super) async fn remember_reset_credits(
        &self,
        account_id: &ProviderAccountId,
        credits: &ProviderResetCredits,
    ) -> Result<(), AdminError> {
        let Some(mut record) = self
            .accounts
            .reset_credit_automation(account_id.as_str())
            .await
            .map_err(map_automation_store_error)?
        else {
            return Ok(());
        };
        if !record.enabled {
            return Ok(());
        }
        let now = Utc::now();
        self.observe_reset_credits(&mut record, credits, now)?;
        reschedule(
            &mut record,
            Trigger::from_settings(&self.automation_settings().await?),
            now,
        );
        self.save_automation(&mut record, None).await
    }

    pub(super) async fn forget_redeemed_credit(
        &self,
        account_id: &ProviderAccountId,
        credit_id: Option<&str>,
    ) -> Result<(), AdminError> {
        // 只重试本地清理；上游消费已经确认，不能因计划版本冲突再次发送
        let mut retries = 2;
        loop {
            let Some(mut record) = self
                .accounts
                .reset_credit_automation(account_id.as_str())
                .await
                .map_err(map_automation_store_error)?
            else {
                return Ok(());
            };
            let now = Utc::now();
            if let Some(id) = credit_id {
                let count = record.state.credits.len();
                record.state.credits.retain(|credit| credit.id != id);
                if record.state.credits.len() == count {
                    return Ok(());
                }
            } else {
                // 上游未指明用掉的卡片，先撤销基于旧库存的计划并重新发现
                record.state.credits.clear();
                record.state.next_discovery_at = now;
            }
            reschedule(
                &mut record,
                Trigger::from_settings(&self.automation_settings().await?),
                now,
            );
            match self.save_automation(&mut record, None).await {
                Err(error)
                    if error.kind() == crate::model::AdminErrorKind::Conflict && retries > 0 =>
                {
                    retries -= 1;
                }
                result => return result,
            }
        }
    }

    async fn automation_failed(
        &self,
        record: &mut ResetCreditAutomation,
        trigger: Trigger,
        now: DateTime<Utc>,
    ) -> Result<(), AdminError> {
        if record.state.pending.is_none() && record.state.retry_at.is_none() {
            record.state.next_discovery_at =
                next_discovery(now, self.timezone, OsRng.next_u64())
                    .ok_or_else(|| AdminError::internal("无法计算重置卡发现时间"))?;
            record.state.retry_at = None;
            record.state.last_result = Some("discovery_failed".to_owned());
            reschedule(record, trigger, now);
            return self.save_automation(record, None).await;
        }
        record.state.failures = record.state.failures.saturating_add(1);
        let delay = (30_i64 * 2_i64.pow(record.state.failures.min(4) - 1)).min(300)
            + i64::from(OsRng.next_u32() % 30);
        record.state.retry_at = Some(now + chrono::Duration::seconds(delay));
        record.state.last_result = Some(
            if record.state.pending.is_some() {
                "pending"
            } else {
                "discovery_failed"
            }
            .to_owned(),
        );
        reschedule(record, trigger, now);
        self.save_automation(record, None).await
    }

    /// 暂不满足条件不丢弃卡片，也不创建未决消费，允许到期前再次判断
    async fn defer_automation(
        &self,
        record: &mut ResetCreditAutomation,
        trigger: Trigger,
        reason: &str,
    ) -> Result<(), AdminError> {
        let now = Utc::now();
        let retry = now + chrono::Duration::seconds(30 + i64::from(OsRng.next_u32() % 30));
        record.state.retry_at = Some(
            record
                .state
                .credits
                .iter()
                .map(|credit| credit.expires_at)
                .min()
                .map_or(retry, |expiry| retry.min(expiry)),
        );
        record.state.last_result = Some(reason.to_owned());
        record.state.failures = 0;
        reschedule(record, trigger, now);
        self.save_automation(record, None).await
    }

    async fn reset_credit_quota(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderQuota, AdminError> {
        let (item, provider) = self.provider_for_account(account_id).await?;
        if refresh {
            item.account.require_outbound_access()?;
        }
        provider
            .quota(ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh,
                rolling_usage: None,
            })
            .await
            .map_err(|error| map_provider_error(error, "reset-credit weekly quota"))
    }

    pub(super) async fn reconcile_automation(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(), AdminError> {
        // 其他节点正在处理时保留到期时间，由下一轮重新判断
        let Some(mut guard) = self.try_reset_credit_lock(account_id).await? else {
            return Ok(());
        };
        let Some(mut record) = self
            .accounts
            .reset_credit_automation(account_id.as_str())
            .await
            .map_err(map_automation_store_error)?
        else {
            return Ok(());
        };
        if !record.enabled {
            return Ok(());
        }
        match self.require_reset_credit_automation(account_id).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                record.next_run_at = next_discovery(Utc::now(), self.timezone, OsRng.next_u64())
                    .ok_or_else(|| AdminError::internal("无法计算重置卡发现时间"))?;
                self.save_automation(&mut record, None).await?;
                return Err(error);
            }
        }
        let now = Utc::now();
        let settings = self.automation_settings().await?;
        let trigger = Trigger::from_settings(&settings);
        record
            .state
            .credits
            .retain(|credit| credit.expires_at > now);
        if record
            .state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.credit.expires_at <= now)
        {
            record.state.pending = None;
            record.state.retry_at = None;
            record.state.last_result = Some("expired_unknown".to_owned());
            record.state.awaiting_weekly_recovery_since = Some(now);
        }
        let due_credit = record
            .state
            .credits
            .iter()
            .any(|credit| trigger.expiry_due(account_id.as_str(), credit, now));
        if record.state.retry_at.is_some_and(|retry| retry > now)
            && !(due_credit && trigger.expiry_overrides_retry(&record.state))
        {
            reschedule(&mut record, trigger, now);
            return self.save_automation(&mut record, None).await;
        }
        let context = MutationContext {
            actor: MutationActor::System,
            request_id: "reset-credit-automation".to_owned(),
        };
        if let Some(pending) = record.state.pending.as_ref() {
            // 接管未决消费时先核对原卡，缺失不等于已确认消费，也不能换卡重试
            let id = pending.credit.id.clone();
            let credits = match self
                .reset_credits_upstream(&context, account_id.clone())
                .await
            {
                Ok(credits) => credits,
                Err(error) => {
                    self.automation_failed(&mut record, trigger, Utc::now())
                        .await?;
                    return Err(error);
                }
            };
            let checked = Utc::now();
            self.observe_reset_credits(&mut record, &credits, checked)?;
            if !record.state.credits.iter().any(|credit| credit.id == id) {
                return self.automation_failed(&mut record, trigger, checked).await;
            }
            // 用持久版本竞争同一次重试，仍只使用原幂等键
            record.state.retry_at = Some(checked + chrono::Duration::seconds(30));
            reschedule(&mut record, trigger, checked);
            self.save_automation(&mut record, None).await?;
        }
        let early_limit = trigger.weekly_trigger();
        let recovering = record.state.awaiting_weekly_recovery_since.is_some();
        let mut early_due = false;
        if record.state.pending.is_none() && trigger.needs_weekly_observation(&record.state) {
            // 发现任务或临期计划可能提前唤醒，只有到达恢复检查时间才访问上游
            let refresh = recovering
                && record
                    .state
                    .next_weekly_check_at
                    .is_some_and(|at| at <= now);
            match self.reset_credit_quota(account_id, refresh).await {
                Ok(quota) => {
                    if recovering {
                        observe_weekly_recovery(&mut record.state, &quota, trigger);
                    } else if let Some(limit) = early_limit {
                        early_due = weekly_remaining(&quota)
                            .is_some_and(|remaining| trigger.eligible(remaining, limit));
                    }
                }
                Err(error) => {
                    // 额度读取失败不能阻塞独立的卡片发现计划
                    tracing::warn!(
                        account_id = account_id.as_str(),
                        error_kind = error.kind().as_str(),
                        "重置卡周额度读取失败"
                    );
                }
            }
        }
        schedule_weekly_check(&mut record.state, trigger, now);
        if record.state.pending.is_none()
            && (due_credit
                || early_due
                || record.state.next_discovery_at <= now
                || record.state.retry_at.is_some())
        {
            // 先保存下一次发现，查询被取消或进程重启也不会重复刷普通发现接口
            if record.state.next_discovery_at <= now {
                record.state.next_discovery_at =
                    next_discovery(now, self.timezone, OsRng.next_u64())
                        .ok_or_else(|| AdminError::internal("无法计算重置卡发现时间"))?;
            }
            if due_credit || early_due || record.state.retry_at.is_some() {
                record.state.retry_at = Some(now + chrono::Duration::seconds(30));
            }
            reschedule(&mut record, trigger, now);
            self.save_automation(&mut record, None).await?;
            // 真正消费前重新核对卡片；每日发现结果也可直接承担本次核对
            match self
                .reset_credits_upstream(&context, account_id.clone())
                .await
            {
                Ok(credits) => self.observe_reset_credits(&mut record, &credits, Utc::now())?,
                Err(error) => {
                    self.automation_failed(&mut record, trigger, Utc::now())
                        .await?;
                    return Err(error);
                }
            }
            // 只按复查后的卡片判断临期，旧计划不能让替换卡跳过额度核实
            let credits = &record.state.credits;
            let expiring_credit = |now| {
                credits.iter().find(|credit| {
                    credit.expires_at > now && trigger.expiry_due(account_id.as_str(), credit, now)
                })
            };
            let expiring = expiring_credit(Utc::now());
            let selected = expiring.or_else(|| credits.first().filter(|_| early_due));
            if let Some(mut credit) = selected {
                if let Some(limit) = trigger.quota_limit(expiring.is_some()) {
                    let quota = self.reset_credit_quota(account_id, true).await;
                    // 周额度复查期间可能已到临期时间，独立的临期计划不受复查结果影响
                    let due = early_limit.and_then(|_| expiring_credit(Utc::now()));
                    let reason = match (due, quota) {
                        (Some(due), _) => {
                            credit = due;
                            None
                        }
                        (None, Ok(quota)) => match weekly_remaining(&quota) {
                            Some(remaining) if trigger.eligible(remaining, limit) => None,
                            Some(_) => Some("weekly_quota_above_threshold"),
                            None => Some("weekly_quota_unavailable"),
                        },
                        (None, Err(error)) => {
                            self.defer_automation(&mut record, trigger, "weekly_quota_unavailable")
                                .await?;
                            return Err(error);
                        }
                    };
                    if let Some(reason) = reason {
                        return self.defer_automation(&mut record, trigger, reason).await;
                    }
                }
                // 刷新额度期间卡片可能到期，不能把已过期卡片持久化为待消费
                if credit.expires_at <= Utc::now() {
                    record
                        .state
                        .credits
                        .retain(|credit| credit.expires_at > Utc::now());
                    reschedule(&mut record, trigger, Utc::now());
                    return self.save_automation(&mut record, None).await;
                }
                record.state.pending = Some(PendingResetCredit {
                    credit: credit.clone(),
                    redeem_request_id: uuid::Uuid::new_v4().to_string(),
                });
                record.state.last_result = Some("pending".to_owned());
                record.state.retry_at = Some(Utc::now() + chrono::Duration::seconds(30));
                reschedule(&mut record, trigger, Utc::now());
                // 必须在发送消费请求前落盘，进程退出或响应丢失继续使用相同幂等键
                self.save_automation(&mut record, None).await?;
            }
        }
        let Some(pending) = record.state.pending.clone() else {
            reschedule(&mut record, trigger, Utc::now());
            return self.save_automation(&mut record, None).await;
        };
        let command = ConsumeProviderResetCredit {
            account_id: account_id.clone(),
            credit_id: Some(pending.credit.id.clone()),
            redeem_request_id: uuid::Uuid::parse_str(&pending.redeem_request_id)
                .map_err(|_| AdminError::internal("重置卡幂等键不合法"))?,
        };
        match self
            .consume_reset_credit_upstream(&context, command, guard.as_mut())
            .await
        {
            Ok(result) => {
                let confirmed = matches!(result.code.as_str(), "reset" | "already_redeemed");
                record.state.pending = None;
                if confirmed {
                    let confirmed_at = Utc::now();
                    record.state.awaiting_weekly_recovery_since = Some(confirmed_at);
                    // 首次复查与已确认的消费一起落库，即时回读失败或中断也可继续
                    record.state.next_weekly_check_at =
                        Some(next_recovery_check(confirmed_at, confirmed_at));
                }
                if result.code == "nothing_to_reset" {
                    return self
                        .defer_automation(&mut record, trigger, "nothing_to_reset")
                        .await;
                }
                record
                    .state
                    .credits
                    .retain(|credit| credit.id != pending.credit.id);
                record.state.retry_at = None;
                record.state.failures = 0;
                record.state.last_result = Some(if confirmed {
                    result.code
                } else {
                    "not_redeemed".to_owned()
                });
                reschedule(&mut record, trigger, Utc::now());
                // 已确认的结果先落盘，再刷新额度；观测失败不能重放已完成的消费
                self.save_automation(&mut record, None).await?;
                if confirmed
                    && let Ok(account) = self.quota(account_id, true).await
                    && observe_weekly_recovery(&mut record.state, &account.quota, trigger)
                {
                    let now = Utc::now();
                    schedule_weekly_check(&mut record.state, trigger, now);
                    reschedule(&mut record, trigger, now);
                    self.save_automation(&mut record, None).await?;
                }
            }
            Err(error) => {
                self.automation_failed(&mut record, trigger, Utc::now())
                    .await?;
                return Err(error);
            }
        }
        Ok(())
    }
}

/// 复用账号周窗口归属，忽略短期、模型专属和过期窗口
fn weekly_remaining(quota: &ProviderQuota) -> Option<f64> {
    quota
        .usage_windows()
        .find(|(window, period)| {
            *period == AccountUsagePeriod::Weekly
                && window.reset_at.is_some_and(|end| end > Utc::now())
        })
        .and_then(|(window, _)| window.used_percent)
        .filter(|used| used.is_finite())
        .map(|used| 100.0 - used.clamp(0.0, 100.0))
}

fn weekly_low(remaining: f64, limit: u32) -> bool {
    remaining < 100.0 && remaining <= f64::from(limit)
}

// 按消费确认时间计算，错过多个检查点时不补发请求
fn next_recovery_check(since: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    [10, 30, 60, 120]
        .into_iter()
        .map(|seconds| since + chrono::Duration::seconds(seconds))
        .find(|at| *at > now)
        .unwrap_or_else(|| now + chrono::Duration::minutes(5))
}

fn schedule_weekly_check(
    state: &mut ResetCreditAutomationState,
    trigger: Trigger,
    started_at: DateTime<Utc>,
) {
    if let Some(since) = state.awaiting_weekly_recovery_since {
        // 提前唤醒时即使读缓存跨过了检查点，也不能跳过本次主动刷新
        if state.next_weekly_check_at.is_none_or(|at| at <= started_at) {
            state.next_weekly_check_at = Some(next_recovery_check(since, Utc::now()));
        }
    } else {
        state.next_weekly_check_at = trigger
            .weekly_trigger()
            .map(|_| started_at + chrono::Duration::seconds(60 + i64::from(OsRng.next_u32() % 30)));
    }
}

fn observe_weekly_recovery(
    state: &mut ResetCreditAutomationState,
    quota: &ProviderQuota,
    trigger: Trigger,
) -> bool {
    // 仅临期模式没有提前用卡阈值，周额度恢复为正即可结束复查
    let limit = trigger.weekly_trigger().unwrap_or(0);
    if let Some(since) = state.awaiting_weekly_recovery_since
        && quota.observed_at.is_some_and(|at| at > since)
        && !quota.weekly_recovery_pending
        && weekly_remaining(quota).is_some_and(|remaining| !weekly_low(remaining, limit))
    {
        state.awaiting_weekly_recovery_since = None;
        return true;
    }
    false
}

/// 当地次日随机发现时间；随机数由调用者提供，结果持久化后不会因重启重抽
fn next_discovery(
    now: DateTime<Utc>,
    timezone: DeploymentTimeZone,
    random: u64,
) -> Option<DateTime<Utc>> {
    let start = timezone.days_after(now, 1)?;
    let end = timezone.days_after(now, 2)?;
    let seconds = u64::try_from((end - start).num_seconds()).ok()?;
    if seconds == 0 {
        return None;
    }
    start.checked_add_signed(chrono::Duration::seconds(
        i64::try_from(random % seconds).ok()?,
    ))
}

fn reschedule(record: &mut ResetCreditAutomation, trigger: Trigger, now: DateTime<Utc>) {
    let expiry = trigger
        .expiry_lead()
        .and_then(|lead| record.state.next_consumption(&record.account_id, lead));
    record.next_run_at = if let Some(retry) = &mut record.state.retry_at {
        // 提前用卡的重试不能推迟下一次临期触发，未决消费仍按原键退避
        if trigger.weekly_trigger().is_some()
            && record.state.pending.is_none()
            && let Some(due) = expiry.filter(|due| *due > now)
        {
            *retry = (*retry).min(due);
        }
        *retry
    } else if record.state.pending.is_some() {
        now
    } else {
        let weekly = trigger
            .needs_weekly_observation(&record.state)
            .then(|| record.state.next_weekly_check_at.unwrap_or(now));
        expiry
            .into_iter()
            .chain(weekly)
            .fold(record.state.next_discovery_at, DateTime::min)
    };
}
