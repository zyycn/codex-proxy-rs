//! 账号管理请求、响应与查询 wire contract

use super::*;

// 协议 crate 不依赖 OpenAPI，沿用其真实 Serde 编码作为可选档位。
#[cfg(feature = "openapi")]
fn daybreak_schema() -> utoipa::openapi::Array {
    use gateway_protocol::request::Daybreak;
    use utoipa::openapi::{ObjectBuilder, Type};
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(
            [Daybreak::Blue, Daybreak::Red].map(|tier| serde_json::json!(tier)),
        ))
        .to_array_builder()
        .build()
}

pub(super) fn proxy_selection(
    id: Option<String>,
) -> Result<Option<gateway_admin::model::proxies::AccountProxySelection>, WireValidationError> {
    use gateway_admin::model::proxies::AccountProxySelection;
    let Some(id) = id else { return Ok(None) };
    if id.is_empty() {
        return Ok(Some(AccountProxySelection::Direct));
    }
    if id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(WireValidationError::new("outboundProxyId"));
    }
    Ok(Some(AccountProxySelection::Saved(id)))
}

/// 账号列表查询参数
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListQuery {
    pub page: Option<u32>,
    pub page_size: Option<u32>,
    pub provider: Option<String>,
    pub group_id: Option<String>,
    pub search: Option<String>,
    pub status: Option<String>,
    pub sort_by: Option<String>,
    pub sort_direction: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchUpdateAccountsRequest {
    pub quota_settings: Option<gateway_core::account::AccountQuotaSettings>,
    pub auto_use_quota_credits: Option<bool>,
    pub outbound_proxy_id: Option<String>,
    pub account_ids: Vec<String>,
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable_limit")]
    pub concurrency_limit: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable_limit")]
    pub rpm_limit: Option<Option<u32>>,
    pub weight: Option<u64>,
    pub model_access: Option<gateway_core::account::AccountModelAccess>,
    pub group_ids: Option<Vec<String>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BatchUpdatedAccountsData {
    account_ids: Vec<String>,
    config_revision: u64,
}

impl From<AccountsUpdateResult> for BatchUpdatedAccountsData {
    fn from(result: AccountsUpdateResult) -> Self {
        Self {
            account_ids: result
                .account_ids
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
            config_revision: result.config_revision.get(),
        }
    }
}

pub(super) fn deserialize_optional_nullable_limit<
    'de,
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

impl BatchUpdateAccountsRequest {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        if self.account_ids.is_empty()
            || self.account_ids.len() > MAX_ACCOUNT_GROUP_BATCH
            || self
                .account_ids
                .iter()
                .any(|id| require_account_id(id, "accountIds").is_err())
            || self.account_ids.iter().collect::<BTreeSet<_>>().len() != self.account_ids.len()
        {
            return Err(WireValidationError::new("accountIds"));
        }
        if let Some(group_ids) = &self.group_ids {
            validate_wire_group_ids(group_ids)?;
        }
        self.concurrency_limit
            .map(parse_concurrency_limit)
            .transpose()?;
        self.weight.map(parse_account_weight).transpose()?;
        if self.quota_settings.is_none()
            && self.auto_use_quota_credits.is_none()
            && self.enabled.is_none()
            && self.concurrency_limit.is_none()
            && self.rpm_limit.is_none()
            && self.weight.is_none()
            && self.group_ids.is_none()
            && self.model_access.is_none()
            && self.outbound_proxy_id.is_none()
        {
            return Err(WireValidationError::new("accountSettings"));
        }
        Ok(())
    }

    pub(super) fn into_command(self) -> Result<BatchUpdateAccounts, WireValidationError> {
        self.validate()?;
        Ok(BatchUpdateAccounts {
            quota_settings: self.quota_settings,
            auto_use_quota_credits: self.auto_use_quota_credits,
            outbound_proxy: proxy_selection(self.outbound_proxy_id)?,
            account_ids: self.account_ids,
            enabled: self.enabled,
            rpm_limit: self.rpm_limit,
            concurrency_limit: self
                .concurrency_limit
                .map(parse_concurrency_limit)
                .transpose()?,
            weight: self.weight.map(parse_account_weight).transpose()?,
            model_access: self.model_access,
            group_ids: self
                .group_ids
                .as_deref()
                .map(validate_wire_group_ids)
                .transpose()?,
        })
    }
}

impl ListQuery {
    /// 解析并校验全部 wire 字段，生成 Admin 查询命令
    pub fn validate(self) -> Result<AccountListQuery, WireValidationError> {
        let (page, page_size) = crate::validation::pagination(self.page, self.page_size)?;
        let provider_kind = parse_provider(self.provider.as_deref().unwrap_or_default())?;
        let group_filter = match self.group_id.as_deref().map(str::trim) {
            None | Some("") => None,
            Some("ungrouped") => Some(AccountGroupFilter::Ungrouped),
            Some(value) => Some(AccountGroupFilter::Group(
                AccountGroupId::new(value.to_owned())
                    .map_err(|_| WireValidationError::new("groupId"))?,
            )),
        };
        let search = self
            .search
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if search.as_deref().is_some_and(|value| {
            value.len() > MAX_SEARCH_BYTES || value.chars().any(char::is_control)
        }) {
            return Err(WireValidationError::new("search"));
        }
        let status = match self.status.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => Some(
                DomainAccountStatus::parse(&value.to_ascii_lowercase())
                    .ok_or_else(|| WireValidationError::new("status"))?,
            ),
        };
        let sort = parse_sort(self.sort_by.as_deref(), self.sort_direction.as_deref())?;
        Ok(AccountListQuery {
            page,
            page_size,
            provider_kind,
            group_filter,
            search,
            status,
            sort,
        })
    }
}

fn parse_provider(value: &str) -> Result<Option<ProviderKind>, WireValidationError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    super::credentials::parse_native_provider(value).map(Some)
}

fn parse_sort(
    fields: Option<&str>,
    directions: Option<&str>,
) -> Result<Vec<AccountSort>, WireValidationError> {
    let (fields, directions) = match (fields, directions) {
        (None, None) => return Ok(Vec::new()),
        (Some(fields), Some(directions)) => (fields, directions),
        (Some(_), None) => return Err(WireValidationError::required("sortDirection")),
        (None, Some(_)) => return Err(WireValidationError::required("sortBy")),
    };
    let mut sort = Vec::<AccountSort>::new();
    let mut directions = directions.split(',');
    for field in fields.split(',') {
        let field = parse_sort_field(field).ok_or_else(|| WireValidationError::new("sortBy"))?;
        if sort.iter().any(|rule| rule.field == field) {
            return Err(WireValidationError::new("sortBy"));
        }
        let direction = directions
            .next()
            .ok_or_else(|| WireValidationError::new("sortDirection"))?;
        let direction = parse_sort_direction(direction)
            .ok_or_else(|| WireValidationError::new("sortDirection"))?;
        sort.push(AccountSort { field, direction });
    }
    if directions.next().is_some() {
        return Err(WireValidationError::new("sortDirection"));
    }
    Ok(sort)
}

fn parse_sort_field(value: &str) -> Option<AccountSortField> {
    match value.trim() {
        "name" => Some(AccountSortField::Name),
        "outboundProxy" => Some(AccountSortField::OutboundProxy),
        "status" => Some(AccountSortField::Status),
        "planType" => Some(AccountSortField::PlanType),
        "usage" => Some(AccountSortField::Usage),
        "groups" => Some(AccountSortField::Groups),
        "lastUsedAt" => Some(AccountSortField::LastUsedAt),
        "expiresAt" => Some(AccountSortField::ExpiresAt),
        _ => None,
    }
}

fn parse_sort_direction(value: &str) -> Option<SortDirection> {
    match value.trim().to_ascii_lowercase().as_str() {
        "asc" => Some(SortDirection::Asc),
        "desc" => Some(SortDirection::Desc),
        _ => None,
    }
}

/// 账号列表响应数据
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPageData {
    pub items: Vec<AccountView>,
    pub page: PageMeta,
    pub summary: AccountSummaryView,
}

/// 账号概览计数
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummaryView {
    pub total: u64,
    pub normal: u64,
    pub quota_paused: u64,
    pub quota_exhausted: u64,
    pub rate_limited: u64,
    pub disabled: u64,
    pub error: u64,
}

/// 一条安全账号视图
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "openapi", schema(schema_with = daybreak_schema))]
    pub daybreak: Vec<gateway_protocol::request::Daybreak>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub schedule_duty: Option<gateway_core::account::duty::ScheduleDuty>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub platform_icon: Option<String>,
    pub quota_settings: gateway_core::account::AccountQuotaSettings,
    pub auto_use_quota_credits: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub upstream: Option<super::AccountUpstreamInfoView>,
    pub capabilities: AccountCapabilitiesView,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub outbound_proxy_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub outbound_proxy_endpoint: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub outbound_proxy_summary: Option<gateway_admin::model::proxies::AccountProxySummary>,
    pub id: String,
    pub name: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub notes: Option<String>,
    pub provider: String,
    pub groups: Vec<AccountGroupRefView>,
    pub resource_ref: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub email: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub account_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub user_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub label: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plan_type: Option<String>,
    /// 后端生成的套餐展示名称；缺失套餐时为“未知套餐”
    pub plan_type_display: String,
    pub authentication_kind: String,
    pub has_refresh_token: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = gateway_core::account::AccountStatus))]
    pub status: String,
    /// `status == "error"` 时的具体原因；其余状态为 `null`
    #[cfg_attr(feature = "openapi", schema(value_type = Option<gateway_core::account::AccountErrorReason>, required = true))]
    pub error_reason: Option<String>,
    /// 最近一次失败的上游错误描述；仅错误状态存在
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub error_message: Option<String>,
    pub enabled: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub concurrency_limit: Option<u32>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub rpm_limit: Option<u32>,
    pub capacity: AccountCapacityView,
    pub weight: u16,
    pub model_access: gateway_core::account::AccountModelAccess,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub access_token_expires_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub access_token_expires_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub refresh_token_expires_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_refresh_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_refresh_at_display: Option<String>,
    pub added_at: String,
    pub added_at_display: String,
    pub updated_at: String,
    pub updated_at_display: String,
    pub quota: AccountQuotaView,
    pub usage: AccountUsageView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountCapacityView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub used_slots: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_slots: Option<u64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountCapabilitiesView {
    pub credential_refresh: bool,
    pub reauthorize: bool,
    pub credential_export: bool,
    pub model_catalog_download: bool,
    pub quota_settings_supported: bool,
    pub quota_credits: bool,
    pub quota: bool,
    pub quota_refresh: bool,
    pub quota_forecast: bool,
    pub devices: bool,
    pub profile: bool,
    pub subscription: bool,
    pub avatar: bool,
    pub reset_credits: bool,
    pub consume_reset_credit: bool,
}

impl From<gateway_admin::model::accounts::ProviderAccountCapabilities> for AccountCapabilitiesView {
    fn from(value: gateway_admin::model::accounts::ProviderAccountCapabilities) -> Self {
        Self {
            credential_refresh: value.credential_refresh,
            reauthorize: value.reauthorize,
            credential_export: value.credential_export,
            model_catalog_download: value.model_catalog_download,
            quota: value.quota,
            quota_refresh: value.quota_refresh,
            quota_forecast: value.quota_forecast,
            devices: value.devices,
            profile: value.profile,
            subscription: value.subscription,
            avatar: value.avatar,
            reset_credits: value.reset_credits,
            quota_settings_supported: value.quota_settings_supported,
            quota_credits: value.quota_credits,
            consume_reset_credit: value.consume_reset_credit,
        }
    }
}

/// 容量估算仅供管理端展示；金额不是订阅账单或可消费余额
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaForecastData {
    pub account_id: String,
    pub generated_at: String,
    pub forecasts: Vec<AccountQuotaForecastView>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaForecastView {
    pub period: AccountUsageWindowKind,
    pub target_days: f64,
    pub extrapolated: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub source: Option<QuotaForecastSourceView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub unavailable_reason: Option<&'static str>,
    pub low_sample: bool,
    pub incomplete_cost: bool,
    pub incomplete_tokens: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub estimated_tokens: Option<u64>,
    pub estimated_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub estimated_usd: Option<f64>,
    pub estimated_usd_display: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaForecastSourceView {
    pub label: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub used_percent: Option<f64>,
    pub used_percent_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub observed_at: Option<String>,
    pub observed_at_display: String,
    pub reset_at: String,
    pub tokens_display: String,
    pub usd_display: String,
}

pub use crate::admin::account_groups::AccountGroupRefView;

/// Provider quota 安全视图
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaView {
    pub model_rate_limits: Vec<AccountModelRateLimitView>,
    pub paused_windows: Vec<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub refreshed_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub refreshed_at_relative: Option<crate::time::RelativeTimeView>,
    pub refreshed_at_display: String,
    pub limit_reached: bool,
    /// 冷却到期或可开始恢复探测的时间；非限流中为 `null`
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub rate_limited_until: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub rate_limit_recovery_display: Option<RateLimitRecoveryView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub rate_limit_reason: Option<RateLimitReasonView>,
    pub recovery_probe_required: bool,
    pub protection_rules: Vec<gateway_core::account::AccountProtectionMatch>,
    pub windows: Vec<AccountQuotaWindowView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub credits: Option<AccountQuotaCreditsView>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitReasonView {
    UpstreamRateLimit,
    ErrorProtection,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RateLimitRecoveryView {
    WaitingForProbe,
    Absolute { value: String },
    Remaining { hours: i64, minutes: i64 },
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountModelRateLimitView {
    pub model: String,
    pub until: String,
    pub until_display: String,
}

/// 上游点数安全视图，不透出额度响应中的其他 Provider 字段
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaCreditsView {
    pub has_credits: bool,
    pub unlimited: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub balance: Option<String>,
}

/// 一个 quota 时间窗口
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaWindowView {
    pub account_wide: bool,
    /// 可确认归属此额度桶的上游模型
    pub model_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub source_account_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub amount: Option<super::AccountQuotaAmountView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub observed_at_display: Option<String>,
    pub stale: bool,
    pub key: String,
    pub group: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub limit_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub limit_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<gateway_admin::model::provider_credentials::ProviderQuotaWindowRole>, required = true))]
    pub role: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub window_seconds: Option<u64>,
    pub label_display: String,
    pub window_label_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub used_percent: Option<f64>,
    pub used_percent_display: String,
    pub limit_reached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub local_usage: Option<AccountQuotaLocalUsageView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub group_denied_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    pub group_denied_until_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reset_at: Option<String>,
    pub reset_at_display: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaLocalUsageView {
    pub request_count: u64,
    pub request_count_display: String,
    pub input_tokens: u64,
    pub input_tokens_display: String,
    pub output_tokens: u64,
    pub output_tokens_display: String,
    pub cached_input_tokens: u64,
    pub cached_input_tokens_display: String,
    pub image_input_tokens: u64,
    pub image_input_tokens_display: String,
    pub image_output_tokens: u64,
    pub image_output_tokens_display: String,
    pub image_request_count: u64,
    pub image_request_failed_count: u64,
    pub total_tokens: u64,
    pub total_tokens_display: String,
    pub request_buckets: Vec<crate::time::RequestBucketView>,
}

/// 账号用量窗口的语义标识，展示名称由管理端本地化
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountUsageWindowKind {
    General,
    Daily,
    RecentWeek,
    Weekly,
    Monthly,
    Quota,
}

impl From<AccountUsagePeriod> for AccountUsageWindowKind {
    fn from(period: AccountUsagePeriod) -> Self {
        match period {
            AccountUsagePeriod::General => Self::General,
            AccountUsagePeriod::Daily => Self::Daily,
            AccountUsagePeriod::RecentWeek => Self::RecentWeek,
            AccountUsagePeriod::Weekly => Self::Weekly,
            AccountUsagePeriod::Monthly => Self::Monthly,
            AccountUsagePeriod::Quota => Self::Quota,
        }
    }
}

/// 账号观测用量
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsageView {
    pub window_kind: AccountUsageWindowKind,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub request_count: Option<u64>,
    pub request_count_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub input_tokens: Option<u64>,
    pub input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub output_tokens: Option<u64>,
    pub output_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub cached_input_tokens: Option<u64>,
    pub cached_input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reasoning_output_tokens: Option<u64>,
    pub reasoning_output_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_input_tokens: Option<u64>,
    pub image_input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_output_tokens: Option<u64>,
    pub image_output_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_request_count: Option<u64>,
    pub image_request_count_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_request_failed_count: Option<u64>,
    pub image_request_failed_count_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_tokens: Option<u64>,
    pub total_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub cache_write_input_tokens: Option<u64>,
    pub cache_write_input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_used_at: Option<String>,
    pub last_used_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_used_at_full_display: Option<String>,
    pub cost_estimate_status: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub known_cost_count: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub partial_cost_count: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub unknown_cost_count: Option<u64>,
    pub costs: Vec<CurrencyCostView>,
    pub models: Vec<ModelUsageView>,
}

/// 凭据在单个上游模型上的观测用量
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageView {
    pub model: String,
    pub request_count: u64,
    pub request_count_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub success_rate: Option<f64>,
    pub success_rate_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub input_tokens: Option<u64>,
    pub input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub output_tokens: Option<u64>,
    pub output_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub cached_input_tokens: Option<u64>,
    pub cached_input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_input_tokens: Option<u64>,
    pub image_input_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_output_tokens: Option<u64>,
    pub image_output_tokens_display: String,
    pub image_request_count: u64,
    pub image_request_count_display: String,
    pub image_request_failed_count: u64,
    pub image_request_failed_count_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_tokens: Option<u64>,
    pub total_tokens_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub billing_amount_usd: Option<String>,
    pub billing_amount_usd_display: String,
    pub cost_estimate_status: String,
    pub known_cost_count: u64,
    pub partial_cost_count: u64,
    pub unknown_cost_count: u64,
    pub costs: Vec<CurrencyCostView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_used_at: Option<String>,
    pub last_used_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_used_at_full_display: Option<String>,
}

/// 单一货币的可查询成本
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrencyCostView {
    pub currency: String,
    pub estimated_amount: String,
    pub estimated_amount_display: String,
}

/// 账号详情类 GET 的固定 ID query
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountIdQuery {
    pub account_id: String,
}

impl AccountIdQuery {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")
    }

    pub(super) fn into_id(self) -> Result<ProviderAccountId, WireValidationError> {
        self.validate()?;
        ProviderAccountId::new(self.account_id).map_err(|_| WireValidationError::new("accountId"))
    }
}

/// 订阅查询允许调用方约束现有代理绑定
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AccountSubscriptionQuery {
    pub account_id: String,
    pub expected_proxy_id: Option<String>,
}

/// 头像 GET 的固定 query；`version` 只参与浏览器缓存键，不进入上游请求
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountProfileAvatarQuery {
    pub account_id: String,
    pub version: Option<String>,
}

impl AccountProfileAvatarQuery {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")?;
        if self.version.as_deref().is_some_and(|version| {
            version.is_empty()
                || version.len() > MAX_AVATAR_VERSION_BYTES
                || !version.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) {
            return Err(WireValidationError::new("version"));
        }
        Ok(())
    }

    pub(super) fn into_id(self) -> Result<ProviderAccountId, WireValidationError> {
        self.validate()?;
        ProviderAccountId::new(self.account_id).map_err(|_| WireValidationError::new("accountId"))
    }
}

const EXPORT_CONFIRMATION: &str = "export_sensitive_accounts";
const EXPORT_VERSION: u8 = 1;

#[cfg(feature = "openapi")]
fn export_confirmation_schema() -> utoipa::openapi::Object {
    use utoipa::openapi::{ObjectBuilder, Type};
    ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some([EXPORT_CONFIRMATION]))
        .build()
}

#[cfg(feature = "openapi")]
fn export_version_schema() -> utoipa::openapi::Object {
    use utoipa::openapi::{ObjectBuilder, Type};
    ObjectBuilder::new()
        .schema_type(Type::Integer)
        .enum_values(Some([EXPORT_VERSION]))
        .build()
}

/// 敏感导出的固定 query；IDs 使用逗号分隔，禁止隐式导出全部账号
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountExportQuery {
    pub account_ids: String,
    #[cfg_attr(feature = "openapi", param(schema_with = export_confirmation_schema))]
    pub confirm: String,
}

impl AccountExportQuery {
    pub fn into_ids(self) -> Result<Vec<ProviderAccountId>, WireValidationError> {
        if self.confirm != EXPORT_CONFIRMATION {
            return Err(WireValidationError::new("confirm"));
        }
        let ids = self
            .account_ids
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        if ids.is_empty()
            || ids.len() > 200
            || ids
                .iter()
                .any(|id| require_account_id(id, "accountIds").is_err())
        {
            return Err(WireValidationError::new("accountIds"));
        }
        let unique = ids.iter().collect::<BTreeSet<_>>();
        if unique.len() != ids.len() {
            return Err(WireValidationError::new("accountIds"));
        }
        ids.into_iter()
            .map(|id| {
                ProviderAccountId::new(id).map_err(|_| WireValidationError::new("accountIds"))
            })
            .collect()
    }
}

/// 账号运行期动作
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountActionRequest {
    pub account_id: String,
}

impl AccountActionRequest {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")
    }

    pub(super) fn into_id(self) -> Result<ProviderAccountId, WireValidationError> {
        self.validate()?;
        ProviderAccountId::new(self.account_id).map_err(|_| WireValidationError::new("accountId"))
    }
}

/// 主动额度重置卡消费请求
/// 幂等键由 UI 生成并在不确定重试时复用，与官方一致
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountResetCreditConsumeRequest {
    pub account_id: String,
    #[serde(default)]
    pub credit_id: Option<String>,
    pub redeem_request_id: String,
}

impl AccountResetCreditConsumeRequest {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")?;
        if self.credit_id.as_deref().is_some_and(|value| {
            let value = value.trim();
            value.is_empty() || value.len() > 512 || value.chars().any(char::is_control)
        }) {
            return Err(WireValidationError::new("creditId"));
        }
        let value = self.redeem_request_id.trim();
        let redeem_request_id =
            Uuid::parse_str(value).map_err(|_| WireValidationError::new("redeemRequestId"))?;
        if redeem_request_id.get_version() != Some(Version::Random)
            || redeem_request_id.hyphenated().to_string() != value
        {
            return Err(WireValidationError::new("redeemRequestId"));
        }
        Ok(())
    }

    pub(super) fn into_command(self) -> Result<ConsumeProviderResetCredit, WireValidationError> {
        self.validate()?;
        Ok(ConsumeProviderResetCredit {
            account_id: ProviderAccountId::new(self.account_id)
                .map_err(|_| WireValidationError::new("accountId"))?,
            credit_id: self.credit_id.map(|value| value.trim().to_owned()),
            redeem_request_id: Uuid::parse_str(&self.redeem_request_id)
                .map_err(|_| WireValidationError::new("redeemRequestId"))?,
        })
    }
}

/// 手工 OAuth 刷新会变更持久 credential
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountRefreshRequest {
    pub account_id: String,
}

impl AccountRefreshRequest {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")
    }

    pub(super) fn into_command(self) -> Result<ProviderAccountId, WireValidationError> {
        self.validate()?;
        ProviderAccountId::new(self.account_id).map_err(|_| WireValidationError::new("accountId"))
    }
}

/// 连接测试 query；测试仍经唯一 Core/Provider 模型请求路径执行
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountTestQuery {
    pub account_id: String,
    pub model_id: String,
}

impl AccountTestQuery {
    pub fn validate(&self) -> Result<(), WireValidationError> {
        require_account_id(&self.account_id, "accountId")?;
        if self.model_id.trim().is_empty() || self.model_id.chars().any(char::is_control) {
            return Err(WireValidationError::new("modelId"));
        }
        Ok(())
    }

    pub(super) fn into_command(
        self,
    ) -> Result<(ProviderAccountId, UpstreamModelId), WireValidationError> {
        self.validate()?;
        Ok((
            ProviderAccountId::new(self.account_id)
                .map_err(|_| WireValidationError::new("accountId"))?,
            UpstreamModelId::new(self.model_id).map_err(|_| WireValidationError::new("modelId"))?,
        ))
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct AccountModelView {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "openapi", schema(schema_with = daybreak_schema))]
    pub daybreak: Vec<gateway_protocol::request::Daybreak>,
    pub id: String,
    pub label: String,
}

impl From<UpstreamModelId> for AccountModelView {
    fn from(model: UpstreamModelId) -> Self {
        let id = model.to_string();
        Self {
            daybreak: Vec::new(),
            label: id.clone(),
            id,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountModelsData {
    pub models: Vec<AccountModelView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub observed_at: Option<String>,
    pub observed_at_display: String,
}

/// 账号模型目录文件；`catalog` 直接作为 Codex `model_catalog_json` 的文件正文落盘
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountModelCatalogData {
    pub model_count: usize,
    pub observed_at: String,
    pub catalog: Value,
}

/// Provider 未给出 Codex 原生目录正文；该结果不能作为客户端目录文件返回
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedModelCatalogDocument;

impl TryFrom<ProviderModelCatalogDocument> for AccountModelCatalogData {
    type Error = UnsupportedModelCatalogDocument;

    /// 目录正文由 Provider 按官方 wire 组装；这里只解析一次用于 JSON 响应，不改写字段
    fn try_from(result: ProviderModelCatalogDocument) -> Result<Self, Self::Error> {
        if result.document.protocol() != "codex" {
            return Err(UnsupportedModelCatalogDocument);
        }
        let catalog = serde_json::from_slice(result.document.body())
            .map_err(|_| UnsupportedModelCatalogDocument)?;
        Ok(Self {
            model_count: result.model_count,
            observed_at: result.observed_at.to_rfc3339(),
            catalog,
        })
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefreshData {
    pub account: AccountView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
pub struct AccountQuotaData {
    pub account: AccountView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDetailData {
    pub account: AccountView,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, serde_json::Value>, required = false))]
    pub credential_configuration: Option<serde_json::Value>,
}

/// 个人资料、累计统计与订阅的统一响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPersonalInfoData {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub profile: Option<AccountProfileStatisticsData>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub profile_error: Option<gateway_admin::model::problem::Problem>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub subscription: Option<AccountSubscriptionData>,
}

impl From<(AccountPersonalInfo, crate::time::TimePresenter)> for AccountPersonalInfoData {
    fn from((info, time): (AccountPersonalInfo, crate::time::TimePresenter)) -> Self {
        let (profile, profile_error) = match info.profile {
            Ok(profile) => (
                Some(AccountProfileStatisticsData::from((profile, time))),
                None,
            ),
            Err(error) => (None, Some(error.into_problem())),
        };
        Self {
            profile,
            profile_error,
            subscription: info
                .subscription
                .map(|value| AccountSubscriptionData::from((value, time))),
        }
    }
}

/// 按需读取的订阅安全字段，不暴露原始上游响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSubscriptionData {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub starts_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub starts_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub expires_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub expires_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plan_type: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub is_active: Option<bool>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub is_delinquent: Option<bool>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub delinquent_since: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub delinquent_since_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub grace_ends_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub grace_ends_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub will_renew: Option<bool>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub billing_period: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub billing_currency: Option<String>,
    pub observed_at: String,
    pub observed_at_display: String,
}

impl From<(ProviderSubscription, crate::time::TimePresenter)> for AccountSubscriptionData {
    fn from((subscription, time): (ProviderSubscription, crate::time::TimePresenter)) -> Self {
        Self {
            starts_at_display: subscription
                .starts_at
                .as_ref()
                .map(|value| time.datetime(value)),
            starts_at: subscription.starts_at.map(|value| value.to_rfc3339()),
            expires_at_display: subscription.expires_at.map(|end| time.datetime(&end)),
            expires_at: subscription.expires_at.map(|end| end.to_rfc3339()),
            plan_type: subscription.plan_type,
            is_active: subscription.is_active,
            is_delinquent: subscription.is_delinquent,
            delinquent_since: subscription.delinquent_since.map(|at| at.to_rfc3339()),
            delinquent_since_display: subscription.delinquent_since.map(|at| time.datetime(&at)),
            grace_ends_at: subscription.grace_ends_at.map(|at| at.to_rfc3339()),
            grace_ends_at_display: subscription.grace_ends_at.map(|at| time.datetime(&at)),
            will_renew: subscription.will_renew,
            billing_period: subscription.billing_period,
            billing_currency: subscription.billing_currency,
            observed_at_display: time.datetime(&subscription.observed_at),
            observed_at: subscription.observed_at.to_rfc3339(),
        }
    }
}

/// Provider 官方个人资料统计响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfileStatisticsData {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub activity_calendar: Option<ProfileActivityCalendar>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub display_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub username: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub image_url: Option<String>,
    pub has_stats_error: bool,
    pub summary: AccountProfileStatisticsSummaryView,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub daily_usage: Option<Vec<AccountProfileDailyUsageView>>,
    pub activity_insights: AccountProfileActivityInsightsView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfileStatisticsSummaryView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_text_tokens: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub peak_tokens: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub longest_task_duration_ms: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub current_streak_days: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub longest_streak_days: Option<u64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfileDailyUsageView {
    pub date: String,
    pub tokens: u64,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfileActivityInsightsView {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub fast_mode_percent: Option<f64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reasoning_effort: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reasoning_effort_percent: Option<f64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub skills_explored: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_skills_used: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub total_threads: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub invocations: Option<Vec<AccountProfileInvocationView>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProfileInvocationView {
    #[serde(rename = "type")]
    pub invocation_type: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plugin_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub plugin_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub skill_id: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub skill_name: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub usage_count: Option<u64>,
}

impl From<(ProviderProfileStatistics, crate::time::TimePresenter)>
    for AccountProfileStatisticsData
{
    fn from((statistics, time): (ProviderProfileStatistics, crate::time::TimePresenter)) -> Self {
        Self {
            activity_calendar: statistics
                .daily_usage
                .as_deref()
                .and_then(|daily| profile_activity_calendar(daily, time.today())),
            display_name: statistics.display_name,
            username: statistics.username,
            image_url: statistics.image_url,
            has_stats_error: statistics.has_stats_error,
            summary: profile_statistics_summary_view(statistics.summary),
            daily_usage: statistics
                .daily_usage
                .map(|daily| daily.into_iter().map(profile_daily_usage_view).collect()),
            activity_insights: profile_activity_insights_view(statistics.activity_insights),
        }
    }
}

const fn profile_statistics_summary_view(
    summary: ProviderProfileStatisticsSummary,
) -> AccountProfileStatisticsSummaryView {
    AccountProfileStatisticsSummaryView {
        total_text_tokens: summary.total_text_tokens,
        peak_tokens: summary.peak_tokens,
        longest_task_duration_ms: summary.longest_task_duration_ms,
        current_streak_days: summary.current_streak_days,
        longest_streak_days: summary.longest_streak_days,
    }
}

fn profile_daily_usage_view(daily: ProviderProfileDailyUsage) -> AccountProfileDailyUsageView {
    AccountProfileDailyUsageView {
        date: daily.date.to_string(),
        tokens: daily.tokens,
    }
}

fn profile_activity_insights_view(
    insights: ProviderProfileActivityInsights,
) -> AccountProfileActivityInsightsView {
    AccountProfileActivityInsightsView {
        fast_mode_percent: insights.fast_mode_percent,
        reasoning_effort: insights.reasoning_effort,
        reasoning_effort_percent: insights.reasoning_effort_percent,
        skills_explored: insights.skills_explored,
        total_skills_used: insights.total_skills_used,
        total_threads: insights.total_threads,
        invocations: insights.invocations.map(|invocations| {
            invocations
                .into_iter()
                .map(profile_invocation_view)
                .collect()
        }),
    }
}

fn profile_invocation_view(invocation: ProviderProfileInvocation) -> AccountProfileInvocationView {
    AccountProfileInvocationView {
        invocation_type: invocation.invocation_type,
        plugin_id: invocation.plugin_id,
        plugin_name: invocation.plugin_name,
        skill_id: invocation.skill_id,
        skill_name: invocation.skill_name,
        usage_count: invocation.usage_count,
    }
}

/// 主动额度重置卡列表响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetCreditsData {
    pub available_count: u64,
    pub credits: Vec<AccountResetCreditView>,
}

/// 一张安全主动额度重置卡视图
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetCreditView {
    pub id: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub status: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub title: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub expires_at: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub expires_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reset_type: Option<String>,
}

/// 主动额度重置卡消费响应
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetCreditResultData {
    pub code: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub credit: Option<AccountResetCreditView>,
}

impl From<(ProviderResetCredit, crate::time::TimePresenter)> for AccountResetCreditView {
    fn from((credit, time): (ProviderResetCredit, crate::time::TimePresenter)) -> Self {
        Self {
            id: credit.id,
            status: credit.status,
            title: credit.title,
            expires_at_display: credit.expires_at.as_ref().map(|value| time.datetime(value)),
            expires_at: credit.expires_at.map(|value| value.to_rfc3339()),
            reset_type: credit.reset_type,
        }
    }
}

impl From<(ProviderResetCredits, crate::time::TimePresenter)> for AccountResetCreditsData {
    fn from((credits, time): (ProviderResetCredits, crate::time::TimePresenter)) -> Self {
        Self {
            available_count: credits.available_count,
            credits: credits
                .credits
                .into_iter()
                .map(|value| AccountResetCreditView::from((value, time)))
                .collect(),
        }
    }
}

impl From<(ProviderResetCreditResult, crate::time::TimePresenter)>
    for AccountResetCreditResultData
{
    fn from((result, time): (ProviderResetCreditResult, crate::time::TimePresenter)) -> Self {
        Self {
            code: result.code,
            credit: result
                .credit
                .map(|value| AccountResetCreditView::from((value, time))),
        }
    }
}

/// Provider-owned 明文导出文档；Debug 永远不输出内部 JSON
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportData {
    #[cfg_attr(feature = "openapi", schema(schema_with = export_version_schema))]
    version: u8,
    exported_at: String,
    file_name: String,
    documents: Vec<Value>,
}

impl From<(AccountExportBundle, crate::time::TimePresenter)> for AccountExportData {
    fn from((bundle, time): (AccountExportBundle, crate::time::TimePresenter)) -> Self {
        let filename = format!(
            "cpr-accounts-{}.json",
            time.label(bundle.exported_at, "%Y-%m-%d")
        );
        let documents = bundle
            .documents
            .into_iter()
            .map(|document| {
                let provider = document.provider_kind.to_string();
                let mut data = provider_document_value(document.document);
                // 仅展开标准账号列表，其他 Provider 文档保持原样
                if let Some(object) = data.as_object_mut()
                    && object.len() == 1
                    && object.get("accounts").is_some_and(Value::is_array)
                {
                    object.insert("provider".into(), Value::String(provider));
                    return data;
                }
                serde_json::json!({"provider": provider, "document": data})
            })
            .collect::<Vec<_>>();
        Self {
            version: EXPORT_VERSION,
            exported_at: bundle.exported_at.to_rfc3339(),
            file_name: filename,
            documents,
        }
    }
}

impl fmt::Debug for AccountExportData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccountExportData(<redacted>)")
    }
}

pub struct AccountConnectionTestEvent {
    pub data: Value,
}

impl From<(DomainConnectionTestEvent, crate::time::TimePresenter)> for AccountConnectionTestEvent {
    fn from((event, time): (DomainConnectionTestEvent, crate::time::TimePresenter)) -> Self {
        let mut data = match event {
            DomainConnectionTestEvent::Started { model } => serde_json::json!({
                "type": "test_start",
                "model": model,
                "text": "正在连接上游"
            }),
            DomainConnectionTestEvent::Request {
                model,
                input_text,
                stream,
                store,
            } => serde_json::json!({
                "type": "request",
                "payload": {
                    "model": model,
                    "input": [{
                        "role": "user",
                        "content": [{ "type": "input_text", "text": input_text }]
                    }],
                    "stream": stream,
                    "store": store
                }
            }),
            DomainConnectionTestEvent::Content { text } => {
                serde_json::json!({ "type": "content", "text": text })
            }
            DomainConnectionTestEvent::Completed => serde_json::json!({
                "type": "test_complete",
                "success": true
            }),
            DomainConnectionTestEvent::Failed {
                source,
                gateway_error_code,
                proxy_hint,
                send_state,
                message,
                provider_error_code,
                provider_error_type,
                upstream_status,
                upstream_content_type,
                upstream_body,
            } => serde_json::json!({
                "type": "error",
                "source": source.as_str(),
                "gatewayErrorCode": gateway_error_code.as_str(),
                "proxyHint": proxy_hint.map(gateway_core::error::ProxyConnectionHint::as_str),
                "sendState": send_state.map(gateway_core::upstream::UpstreamSendState::as_str),
                "error": message,
                "providerErrorCode": provider_error_code,
                "providerErrorType": provider_error_type,
                "upstreamStatus": upstream_status,
                "upstreamContentType": upstream_content_type,
                "upstreamBody": upstream_body
            }),
        };
        let now = Utc::now();
        data["occurredAt"] = now.to_rfc3339().into();
        data["occurredAtDisplay"] = time.datetime(&now).into();
        data["timeDisplay"] = time.time(&now).into();
        Self { data }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileActivityCalendar {
    pub range_label: String,
    pub weeks: Vec<ProfileActivityWeek>,
}
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileActivityWeek {
    pub key: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub month_label: Option<String>,
    pub cells: Vec<ProfileActivityCell>,
}
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileActivityCell {
    pub date: String,
    pub date_display: String,
    pub tokens: u64,
    pub is_future: bool,
}
fn profile_activity_calendar(
    daily: &[ProviderProfileDailyUsage],
    today: chrono::NaiveDate,
) -> Option<ProfileActivityCalendar> {
    use chrono::{Datelike as _, Days};
    let week_start =
        today.checked_sub_days(Days::new(u64::from(today.weekday().num_days_from_sunday())))?;
    let start = week_start.checked_sub_days(Days::new(51 * 7))?;
    let mut counts = std::collections::BTreeMap::<_, u64>::new();
    for entry in daily {
        if entry.date >= start && entry.date <= today {
            let value = counts.entry(entry.date).or_default();
            *value = value.saturating_add(entry.tokens);
        }
    }
    let mut weeks = Vec::with_capacity(52);
    for index in 0..52 {
        let mut cells = Vec::with_capacity(7);
        let mut month_label = None;
        let week = start.checked_add_days(Days::new(index * 7))?;
        for day in 0..7 {
            let date = week.checked_add_days(Days::new(day))?;
            if date.day() == 1 {
                month_label = Some(format!("{}月", date.month()));
            }
            cells.push(ProfileActivityCell {
                date: date.to_string(),
                date_display: format!("{}年{}月{}日", date.year(), date.month(), date.day()),
                tokens: counts.get(&date).copied().unwrap_or_default(),
                is_future: date > today,
            });
        }
        weeks.push(ProfileActivityWeek {
            key: week.to_string(),
            month_label,
            cells,
        });
    }
    Some(ProfileActivityCalendar {
        range_label: format!("{start} 至 {today}"),
        weeks,
    })
}

/// 账号自动使用临期重置卡开关
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountResetCreditAutomationRequest {
    pub account_id: String,
    pub enabled: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetCreditAutomationData {
    pub enabled: bool,
    pub lead_minutes: u32,
    pub also_on_expiry: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub weekly_trigger_remaining_percent: Option<u32>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_discovery_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub next_consume_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_result: Option<String>,
}

impl
    From<(
        gateway_admin::model::reset_credit_automation::ResetCreditAutomationStatus,
        crate::time::TimePresenter,
    )> for AccountResetCreditAutomationData
{
    fn from(
        (status, time): (
            gateway_admin::model::reset_credit_automation::ResetCreditAutomationStatus,
            crate::time::TimePresenter,
        ),
    ) -> Self {
        Self {
            enabled: status.enabled,
            lead_minutes: status.lead_minutes,
            also_on_expiry: status.also_on_expiry,
            weekly_trigger_remaining_percent: status.weekly_trigger_remaining_percent,
            next_discovery_at_display: status
                .next_discovery_at
                .as_ref()
                .map(|value| time.datetime(value)),
            next_consume_at_display: status
                .next_consume_at
                .as_ref()
                .map(|value| time.datetime(value)),
            last_result: status.last_result,
        }
    }
}
