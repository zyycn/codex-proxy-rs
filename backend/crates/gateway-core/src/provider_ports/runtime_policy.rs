//! Provider 运行策略端口及冻结、预热配置

use super::{ProviderRefreshPolicy, ProviderStoreError, ProviderStoreErrorKind};
use crate::{account::OpaqueProviderData, identity::ProviderKind, routing::ConfigRevision};
use futures::future::BoxFuture;

pub trait ProviderRuntimePolicyPort: Send + Sync {
    /// 后台模型操作读取 Provider 全局画像，不读取单个 Client Key 的覆盖
    fn load_request_profile<'a>(
        &'a self,
        _provider: &'a ProviderKind,
    ) -> BoxFuture<'a, Result<Option<OpaqueProviderData>, ProviderStoreError>> {
        Box::pin(async { Ok(None) })
    }

    /// 读取指定平台的全局运行设置，字段及缺省行为由该 Provider 定义
    fn load_provider_settings<'a>(
        &'a self,
        _provider: &'a ProviderKind,
    ) -> BoxFuture<'a, Result<Option<OpaqueProviderData>, ProviderStoreError>> {
        Box::pin(async { Ok(None) })
    }

    /// 后台 OpenAI 操作读取当前全局请求设置
    fn load_openai_request_settings(
        &self,
    ) -> BoxFuture<'_, Result<crate::settings::OpenAiRequestSettings, ProviderStoreError>> {
        Box::pin(async { Ok(Default::default()) })
    }

    /// 按平台和固定任务名原子推进执行游标，重启或时钟回拨后不重复领取
    fn claim_task_slot<'a>(
        &'a self,
        _provider: &'a ProviderKind,
        _task: &'static str,
        _timezone: crate::time::DeploymentTimeZone,
        _slot: chrono::NaiveDateTime,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        Box::pin(async {
            Err(ProviderStoreError::new(
                ProviderStoreErrorKind::Unavailable,
                "claim provider task slot",
            ))
        })
    }
    /// 仅首次启动写入该 Provider 的默认选择；已保存的管理配置始终优先
    fn initialize_request_profile<'a>(
        &'a self,
        _provider: &'a ProviderKind,
        initial: OpaqueProviderData,
    ) -> BoxFuture<'a, Result<OpaqueProviderData, ProviderStoreError>> {
        Box::pin(async move { Ok(initial) })
    }

    /// 读取候选配置版本实际引用的全局与 Client Key 画像配置
    ///
    /// 实现必须在同一数据库快照内核对 revision，且只返回画像投影，不能读取 Key
    /// 明文
    /// Provider 代次据此在发布前拒绝已失效的选择
    fn load_request_profile_configurations<'a>(
        &'a self,
        _revision: ConfigRevision,
        _provider: &'a ProviderKind,
    ) -> BoxFuture<'a, Result<Vec<OpaqueProviderData>, ProviderStoreError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn load_refresh_policy(
        &self,
    ) -> BoxFuture<'_, Result<ProviderRefreshPolicy, ProviderStoreError>>;

    /// 读取账号模型预激活策略；默认关闭，只有实现运行时设置的存储需要覆盖
    fn load_warmup_policy(
        &self,
    ) -> BoxFuture<'_, Result<ProviderWarmupPolicy, ProviderStoreError>> {
        Box::pin(async move { Ok(ProviderWarmupPolicy::disabled()) })
    }
}

/// 校验单条五段 Cron 表达式
#[must_use]
pub fn valid_warmup_cron(value: &str) -> bool {
    parse_warmup_cron(value).is_some()
}

fn parse_warmup_cron(value: &str) -> Option<cron::Schedule> {
    if value.len() > 255
        || value != value.trim()
        || value.chars().any(char::is_control)
        || value.split_whitespace().count() != 5
    {
        return None;
    }
    format!("0 {value}").parse().ok()
}

/// 账号模型预激活（预热）策略；来源于 `runtime_settings`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderWarmupPolicy {
    enabled: bool,
    schedules: Vec<cron::Schedule>,
    models: Vec<String>,
}

impl ProviderWarmupPolicy {
    /// 保存设置与创建预热策略使用相同的时间表和模型约束
    pub fn validate_values(
        enabled: bool,
        cron: &str,
        model: Option<&str>,
    ) -> Result<(), &'static str> {
        Self::validate_and_parse(enabled, cron, model).map(|_| ())
    }

    fn validate_and_parse(
        enabled: bool,
        cron: &str,
        model: Option<&str>,
    ) -> Result<Vec<cron::Schedule>, &'static str> {
        if cron.len() > 255 || (enabled && cron.is_empty()) {
            return Err("account_warmup_cron");
        }
        // 分号分隔独立表达式，逗号保留给 Cron 字段内的列表
        let schedules = if cron.is_empty() {
            Vec::new()
        } else {
            cron.split(';')
                .map(parse_warmup_cron)
                .collect::<Option<Vec<_>>>()
                .ok_or("account_warmup_cron")?
        };
        if (enabled && model.is_none()) || !valid_optional_probe_model(model) {
            return Err("account_warmup_model");
        }
        Ok(schedules)
    }

    pub fn try_new(
        enabled: bool,
        cron: &str,
        model: Option<String>,
    ) -> Result<Self, ProviderStoreError> {
        Self::try_new_multiple(enabled, cron, model.into_iter().collect()).map_err(|_| {
            ProviderStoreError::new(
                ProviderStoreErrorKind::InvalidData,
                "validate warmup policy",
            )
        })
    }

    /// 与单模型校验返回相同的字段名，供平台映射到各自的设置路径
    pub fn try_new_multiple(
        enabled: bool,
        cron: &str,
        models: Vec<String>,
    ) -> Result<Self, &'static str> {
        let schedules =
            Self::validate_and_parse(enabled, cron, models.first().map(String::as_str))?;
        if models.len() > 16
            || models.iter().enumerate().any(|(i, model)| {
                !valid_optional_probe_model(Some(model)) || models[..i].contains(model)
            })
        {
            return Err("account_warmup_model");
        }
        Ok(Self {
            enabled,
            schedules,
            models,
        })
    }

    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.models
    }

    /// 部署时区回拨时只接受第一次出现的本地时刻，按平台原子领取整分钟
    pub async fn claim_due_slot(
        &self,
        runtime: &dyn ProviderRuntimePolicyPort,
        provider: &ProviderKind,
        timezone: crate::time::DeploymentTimeZone,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<chrono::NaiveDateTime>, ProviderStoreError> {
        use chrono::Timelike as _;
        let local = timezone.local(now).naive_local();
        if !self.enabled || timezone.resolve_local(local) != Some(now) {
            return Ok(None);
        }
        let slot = local
            .with_second(0)
            .and_then(|t| t.with_nanosecond(0))
            .ok_or_else(|| {
                ProviderStoreError::new(
                    ProviderStoreErrorKind::InvalidData,
                    "resolve warmup minute",
                )
            })?;
        if self.matches_slot(slot)
            && runtime
                .claim_task_slot(provider, "warmup", timezone, slot)
                .await?
        {
            Ok(Some(slot))
        } else {
            Ok(None)
        }
    }

    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            schedules: Vec::new(),
            models: Vec::new(),
        }
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.models.first().map(String::as_str)
    }

    /// 匹配部署时区中的整分钟时刻，时区重叠及执行去重由 Worker 与存储端口负责
    #[must_use]
    pub fn matches_slot(&self, slot: chrono::NaiveDateTime) -> bool {
        let instant = slot.and_utc();
        self.schedules
            .iter()
            .any(|schedule| schedule.includes(instant))
    }
}

fn valid_optional_probe_model(model: Option<&str>) -> bool {
    model.is_none_or(|model| {
        !model.is_empty()
            && model.len() <= 128
            && model == model.trim()
            && !model.bytes().any(|byte| byte.is_ascii_control())
    })
}

/// 平台预热短句，空列表使用内置问题；内容仅供上游生成请求使用
#[derive(Default, serde::Deserialize)]
#[serde(try_from = "Vec<String>")]
pub struct WarmupPrompts(Vec<String>);

impl TryFrom<Vec<String>> for WarmupPrompts {
    type Error = &'static str;

    fn try_from(values: Vec<String>) -> Result<Self, Self::Error> {
        if values.len() > 16
            || values.iter().any(|s| {
                s.is_empty()
                    || s.trim() != s
                    || s.chars().count() > 256
                    || s.chars().any(char::is_control)
            })
        {
            return Err("invalid warmup prompts");
        }
        Ok(Self(values))
    }
}

impl WarmupPrompts {
    #[must_use]
    pub fn choose(&self, seed: u64) -> &str {
        const DEFAULTS: [&str; 5] = [
            "周五之后是星期几？",
            "一小时有多少分钟？",
            "一年有几个月？",
            "三角形有几条边？",
            "一周有几天？",
        ];
        if self.0.is_empty() {
            DEFAULTS[seed as usize % DEFAULTS.len()]
        } else {
            &self.0[seed as usize % self.0.len()]
        }
    }
}
