//! Client API Key 管理 wire contract

use crate::SessionState;
use gateway_admin::model::problem::{ArrayItem, CommonError};

use std::{collections::BTreeMap, fmt};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use gateway_admin::model::client_keys::{
    BatchUpdateClientKeys, ClientKeyBudgetPeriod, ClientKeyCursor, ClientKeyCursorValue,
    ClientKeyListQuery, ClientKeyMutation, ClientKeyOptionsQuery, ClientKeyPage, ClientKeyPageSize,
    ClientKeyRecord, ClientKeySecret, ClientKeySort, ClientKeySortField, CreateClientKey,
    CreatedClientKey, DeleteClientKey, ResetClientKeyBudget, SetClientKeyEnabled, SortDirection,
    UpdateClientKey,
};
use gateway_admin::model::problem::KeyError;
use gateway_core::{
    engine::budget::{ClientBudgetLimits, ClientBudgetStatus},
    metering::Decimal,
    policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits},
    routing::{AccountGroupId, ProviderKind},
};
use serde::{Deserialize, Serialize, de::value::StrDeserializer};

use axum::{
    Router,
    extract::State,
    http::{HeaderValue, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{get, post},
};

use super::account_groups::AccountGroupRefView;
use super::wire::ConfigRevisionData;
use super::{AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse, WireValidationError};

const MAX_CURSOR_BYTES: usize = 512;
const MAX_SEARCH_BYTES: usize = 256;
const DEFAULT_PAGE_SIZE: u16 = 50;

type ProviderRequestProfileOverrides = BTreeMap<String, serde_json::Map<String, serde_json::Value>>;
type ProviderRequestProfileOverrideUpdates =
    BTreeMap<String, Option<serde_json::Map<String, serde_json::Value>>>;

fn parse_budget(
    value: Option<String>,
    field: &'static str,
) -> Result<Option<Decimal>, WireValidationError> {
    value
        .map(|value| value.parse().map_err(|_| WireValidationError::new(field)))
        .transpose()
}

/// Client Key 列表查询
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListClientKeysQuery {
    cursor: Option<String>,
    limit: Option<u16>,
    search: Option<String>,
    sort_by: Option<String>,
    sort_direction: Option<String>,
}

impl ListClientKeysQuery {
    /// 校验 wire 边界并直接构造管理用例查询
    pub fn into_command(self) -> Result<ClientKeyListQuery, WireValidationError> {
        let (cursor, page_size) = client_key_pagination(self.cursor.as_deref(), self.limit)?;
        let search = self.search.map(|search| search.trim().to_owned());
        if search.as_deref().is_some_and(|search| {
            search.len() > MAX_SEARCH_BYTES || search.chars().any(char::is_control)
        }) {
            return Err(WireValidationError::new("search"));
        }
        let sort = parse_client_key_sort(
            self.sort_by.as_deref().unwrap_or("createdAt"),
            self.sort_direction.as_deref().unwrap_or("desc"),
        )?;
        Ok(ClientKeyListQuery {
            cursor,
            page_size,
            search: search.filter(|search| !search.is_empty()),
            sort,
        })
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListClientKeyOptionsQuery {
    group_id: Option<String>,
    cursor: Option<String>,
    limit: Option<u16>,
}

impl ListClientKeyOptionsQuery {
    fn into_command(self) -> Result<ClientKeyOptionsQuery, WireValidationError> {
        let (cursor, page_size) = client_key_pagination(self.cursor.as_deref(), self.limit)?;
        let group_id = self
            .group_id
            .map(AccountGroupId::new)
            .transpose()
            .map_err(|_| WireValidationError::new("groupId"))?;
        Ok(ClientKeyOptionsQuery {
            group_id,
            cursor,
            page_size,
        })
    }
}

fn client_key_pagination(
    cursor: Option<&str>,
    limit: Option<u16>,
) -> Result<(Option<ClientKeyCursor>, ClientKeyPageSize), WireValidationError> {
    let cursor = cursor
        .map(|encoded| decode_client_key_cursor(encoded).and_then(domain_cursor))
        .transpose()
        .map_err(|_| WireValidationError::problem("cursor", KeyError::CursorInvalid))?;
    let page_size = ClientKeyPageSize::new(limit.unwrap_or(DEFAULT_PAGE_SIZE))
        .map_err(|_| WireValidationError::range("limit", 1, usize::from(u16::MAX)))?;
    Ok((cursor, page_size))
}

// 列表参数和自描述游标使用同一组字段名与方向，领域类型不依赖 HTTP 的序列化约定
fn parse_client_key_sort(
    field: &str,
    direction: &str,
) -> Result<ClientKeySort, WireValidationError> {
    type Param<'a> = StrDeserializer<'a, serde::de::value::Error>;
    Ok(ClientKeySort {
        field: SortFieldWire::deserialize(Param::new(field))
            .map_err(|_| WireValidationError::new("sortBy"))?,
        direction: SortDirectionWire::deserialize(Param::new(direction))
            .map_err(|_| WireValidationError::new("sortDirection"))?,
    })
}

/// 创建 Client Key 请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateClientKeyRequest {
    #[serde(default)]
    validity: gateway_core::policy::ClientKeyValidity,
    #[serde(default)]
    peer_sharing: gateway_core::policy::ClientPeerSharing,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, serde_json::Value>>))]
    provider_request_profile_overrides: ProviderRequestProfileOverrides,
    custom_key: Option<String>,
    name: String,
    label: Option<String>,
    group_ids: Vec<String>,
    max_concurrency: u64,
    requests_per_minute: u64,
    daily_limit_usd: Option<String>,
    weekly_limit_usd: Option<String>,
}

impl fmt::Debug for CreateClientKeyRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateClientKeyRequest")
            .field("name", &self.name)
            .field("custom_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

// 创建与编辑使用相同的公开字段名，先收集所有校验错误，再构造命令
struct KeyForm {
    group_ids: Vec<AccountGroupId>,
    limits: RateLimits,
    daily: Option<Decimal>,
    weekly: Option<Decimal>,
}

impl KeyForm {
    fn parse(
        name: &str,
        label: Option<&str>,
        groups: Vec<String>,
        limits: RateLimits,
        daily: Option<String>,
        weekly: Option<String>,
    ) -> Result<Self, WireValidationError> {
        let group_ids = validate_group_ids(groups);
        let daily = parse_budget(daily, "dailyLimitUsd");
        let weekly = parse_budget(weekly, "weeklyLimitUsd");
        WireValidationError::check([
            validate_required_text(name, "name").as_ref().err(),
            validate_optional_text(label, "label").as_ref().err(),
            group_ids.as_ref().err(),
            validate_limit(limits.max_concurrency, "maxConcurrency")
                .as_ref()
                .err(),
            validate_limit(limits.requests_per_minute, "requestsPerMinute")
                .as_ref()
                .err(),
            daily.as_ref().err(),
            weekly.as_ref().err(),
        ])?;
        Ok(Self {
            group_ids: group_ids?,
            limits,
            daily: daily?,
            weekly: weekly?,
        })
    }
}

impl CreateClientKeyRequest {
    /// 校验 wire 边界并直接构造管理用例命令
    pub fn into_command(self) -> Result<CreateClientKey, WireValidationError> {
        let form = KeyForm::parse(
            &self.name,
            self.label.as_deref(),
            self.group_ids,
            RateLimits {
                max_concurrency: self.max_concurrency,
                requests_per_minute: self.requests_per_minute,
            },
            self.daily_limit_usd,
            self.weekly_limit_usd,
        );
        let custom_key = self
            .custom_key
            .filter(|key| !key.is_empty())
            .map(PlaintextClientApiKey::new)
            .transpose()
            .map_err(|_| WireValidationError::new("customKey"));
        let profiles = normalize_request_profile_overrides(self.provider_request_profile_overrides);
        WireValidationError::check([
            form.as_ref().err(),
            custom_key.as_ref().err(),
            profiles.as_ref().err(),
        ])?;
        let form = form?;
        Ok(CreateClientKey {
            validity: self.validity,
            peer_sharing: self.peer_sharing,
            request_profile_overrides: profiles?,
            custom_key: custom_key?,
            name: self.name,
            label: self.label,
            group_ids: form.group_ids,
            budget: ClientBudgetLimits {
                daily_usd: form.daily.unwrap_or_default(),
                weekly_usd: form.weekly.unwrap_or_default(),
            },
            limits: form.limits,
        })
    }
}

/// 更新 Client Key 请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateClientKeyRequest {
    validity: Option<gateway_core::policy::ClientKeyValidity>,
    peer_sharing: Option<gateway_core::policy::ClientPeerSharing>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, Option<BTreeMap<String, serde_json::Value>>>))]
    provider_request_profile_overrides: ProviderRequestProfileOverrideUpdates,
    id: String,
    name: String,
    label: Option<String>,
    group_ids: Vec<String>,
    max_concurrency: u64,
    requests_per_minute: u64,
    daily_limit_usd: Option<String>,
    weekly_limit_usd: Option<String>,
}

impl UpdateClientKeyRequest {
    /// 校验 wire 边界并直接构造管理用例命令
    pub fn into_command(self) -> Result<UpdateClientKey, WireValidationError> {
        let id = validate_required_text(&self.id, "id").and_then(|()| stored_key_id(self.id));
        let form = KeyForm::parse(
            &self.name,
            self.label.as_deref(),
            self.group_ids,
            RateLimits {
                max_concurrency: self.max_concurrency,
                requests_per_minute: self.requests_per_minute,
            },
            self.daily_limit_usd,
            self.weekly_limit_usd,
        );
        let profiles =
            normalize_request_profile_override_updates(self.provider_request_profile_overrides);
        WireValidationError::check([
            id.as_ref().err(),
            form.as_ref().err(),
            profiles.as_ref().err(),
        ])?;
        let form = form?;
        Ok(UpdateClientKey {
            validity: self.validity,
            peer_sharing: self.peer_sharing,
            request_profile_override_updates: profiles?,
            id: id?,
            name: self.name,
            label: self.label,
            group_ids: form.group_ids,
            daily_limit_usd: form.daily,
            weekly_limit_usd: form.weekly,
            limits: form.limits,
        })
    }
}

/// 重置指定周期已用金额的请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResetClientKeyBudgetRequest {
    id: String,
    period: BudgetResetPeriod,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BudgetResetPeriod {
    Daily,
    Weekly,
    All,
}

impl ResetClientKeyBudgetRequest {
    pub fn into_command(self) -> Result<ResetClientKeyBudget, WireValidationError> {
        validate_required_text(&self.id, "id")?;
        Ok(ResetClientKeyBudget {
            id: stored_key_id(self.id)?,
            period: match self.period {
                BudgetResetPeriod::Daily => ClientKeyBudgetPeriod::Daily,
                BudgetResetPeriod::Weekly => ClientKeyBudgetPeriod::Weekly,
                BudgetResetPeriod::All => ClientKeyBudgetPeriod::All,
            },
        })
    }
}

/// 只携带 ID 的 Client Key mutation 请求
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientKeyMutationRequest {
    id: String,
}

/// 读取一次完整 Key 的 ID query
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams), into_params(parameter_in = Query))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientKeyIdQuery {
    id: String,
}

impl ClientKeyIdQuery {
    pub fn into_id(self) -> Result<String, WireValidationError> {
        validate_required_text(&self.id, "id")?;
        Ok(self.id)
    }

    fn into_domain_id(self) -> Result<ClientApiKeyId, WireValidationError> {
        stored_key_id(self.into_id()?)
    }
}

impl ClientKeyMutationRequest {
    /// 校验请求并取出 ID
    pub fn into_id(self) -> Result<String, WireValidationError> {
        validate_required_text(&self.id, "id")?;
        Ok(self.id)
    }

    fn into_domain_id(self) -> Result<ClientApiKeyId, WireValidationError> {
        stored_key_id(self.into_id()?)
    }
}

/// 列表和额度概览共用密钥账本，独立于统计周期和模型筛选
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientBudgetView {
    daily_limit_usd: String,
    weekly_limit_usd: String,
    daily_used_usd: String,
    weekly_used_usd: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    daily_resets_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    daily_resets_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    weekly_resets_at: Option<DateTime<Utc>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    weekly_resets_at_display: Option<String>,
}

impl ClientBudgetView {
    pub(crate) fn new(budget: &ClientBudgetStatus, time: crate::time::TimePresenter) -> Self {
        let daily_resets_at = budget.daily_resets_at().map(DateTime::from);
        let weekly_resets_at = budget.weekly_resets_at().map(DateTime::from);
        Self {
            daily_limit_usd: budget.limits.daily_usd.canonical(),
            weekly_limit_usd: budget.limits.weekly_usd.canonical(),
            daily_used_usd: budget.daily_used_usd.canonical(),
            weekly_used_usd: budget.weekly_used_usd.canonical(),
            daily_resets_at,
            daily_resets_at_display: daily_resets_at.as_ref().map(|value| time.datetime(value)),
            weekly_resets_at,
            weekly_resets_at_display: weekly_resets_at.as_ref().map(|value| time.datetime(value)),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ClientKeyRoutingScope {
    All,
    Groups,
}

/// 不含完整 Key 的管理端安全视图
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeyView {
    validity: gateway_core::policy::ClientKeyValidity,
    validity_status: gateway_core::policy::ClientKeyValidityStatus,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    starts_at_display: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    expires_at_display: Option<String>,
    peer_sharing: gateway_core::policy::ClientPeerSharing,
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, BTreeMap<String, serde_json::Value>>))]
    provider_request_profile_overrides: ProviderRequestProfileOverrides,
    id: String,
    name: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    label: Option<String>,
    routing_scope: ClientKeyRoutingScope,
    groups: Vec<AccountGroupRefView>,
    provider_kinds: Vec<String>,
    prefix: String,
    enabled: bool,
    max_concurrency: u64,
    requests_per_minute: u64,
    #[serde(flatten)]
    budget: ClientBudgetView,
    created_at: DateTime<Utc>,
    created_at_display: String,
    updated_at: DateTime<Utc>,
    updated_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    last_used_at: Option<DateTime<Utc>>,
    last_used_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    last_used_at_full_display: Option<String>,
}

impl From<(ClientKeyRecord, crate::time::TimePresenter)> for ClientKeyView {
    fn from((record, time): (ClientKeyRecord, crate::time::TimePresenter)) -> Self {
        let routing_scope = if record.groups.is_empty() {
            ClientKeyRoutingScope::All
        } else {
            ClientKeyRoutingScope::Groups
        };
        let provider_request_profile_overrides = record
            .request_profile_overrides
            .into_iter()
            .map(|(provider, profile)| (provider.as_str().to_owned(), profile.into_inner()))
            .collect::<ProviderRequestProfileOverrides>();
        Self {
            provider_request_profile_overrides,
            validity: record.validity,
            validity_status: record.validity.status_at(time.now()),
            starts_at_display: record.validity.starts_at.map(|start| time.datetime(&start)),
            expires_at_display: record.validity.expires_at.map(|end| time.datetime(&end)),
            peer_sharing: record.peer_sharing,
            id: record.id.to_string(),
            name: record.name,
            label: record.label,
            routing_scope,
            groups: record
                .groups
                .into_iter()
                .map(AccountGroupRefView::from)
                .collect(),
            provider_kinds: record
                .provider_kinds
                .into_iter()
                .map(|provider| provider.to_string())
                .collect(),
            prefix: record.prefix,
            enabled: record.enabled,
            max_concurrency: record.limits.max_concurrency,
            requests_per_minute: record.limits.requests_per_minute,
            budget: ClientBudgetView::new(&record.budget, time),
            created_at_display: time.datetime(&record.created_at),
            created_at: record.created_at,
            updated_at_display: time.datetime(&record.updated_at),
            updated_at: record.updated_at,
            last_used_at_display: time.relative_optional(record.last_used_at, time.now()),
            last_used_at_full_display: record
                .last_used_at
                .as_ref()
                .map(|value| time.datetime(value)),
            last_used_at: record.last_used_at,
        }
    }
}

/// Client Key 列表响应数据
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeyListData {
    items: Vec<ClientKeyView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    next_cursor: Option<String>,
    total: u64,
}

impl ClientKeyListData {
    /// 构造 Client Key 列表响应
    #[must_use]
    pub fn new(items: Vec<ClientKeyView>, next_cursor: Option<String>, total: u64) -> Self {
        Self {
            items,
            next_cursor,
            total,
        }
    }
}

impl TryFrom<(ClientKeyPage, crate::time::TimePresenter)> for ClientKeyListData {
    type Error = WireValidationError;

    fn try_from(
        (page, time): (ClientKeyPage, crate::time::TimePresenter),
    ) -> Result<Self, Self::Error> {
        let next_cursor = encode_next_cursor(page.next_cursor)?;
        Ok(Self::new(
            page.items
                .into_iter()
                .map(|value| ClientKeyView::from((value, time)))
                .collect(),
            next_cursor,
            page.total,
        ))
    }
}

fn encode_next_cursor(
    cursor: Option<ClientKeyCursor>,
) -> Result<Option<String>, WireValidationError> {
    cursor
        .map(wire_cursor)
        .as_ref()
        .map(encode_client_key_cursor)
        .transpose()
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
struct ClientKeyOptionView {
    id: String,
    name: String,
    prefix: String,
    enabled: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientKeyOptionsData {
    items: Vec<ClientKeyOptionView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    next_cursor: Option<String>,
}

/// Client Key 创建响应；完整值只允许出现在本次序列化结果中
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedClientKeyData {
    id: String,
    prefix: String,
    plaintext_key: String,
}

impl CreatedClientKeyData {
    /// 构造一次性创建响应
    #[must_use]
    pub fn new(id: String, prefix: String, plaintext_key: String) -> Self {
        Self {
            id,
            prefix,
            plaintext_key,
        }
    }
}

impl From<CreatedClientKey> for CreatedClientKeyData {
    fn from(created: CreatedClientKey) -> Self {
        Self::new(
            created.secret.record.id.to_string(),
            created.secret.record.prefix.clone(),
            created.secret.expose_for_response().to_owned(),
        )
    }
}

impl fmt::Debug for CreatedClientKeyData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreatedClientKeyData")
            .field("id", &self.id)
            .field("prefix", &self.prefix)
            .field("plaintext_key", &"[REDACTED]")
            .finish()
    }
}

/// 仅由显式 reveal 返回一次的完整明文 Key
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevealedClientKeyData {
    id: String,
    plaintext_key: String,
}

impl RevealedClientKeyData {
    #[must_use]
    pub fn new(id: String, plaintext_key: String) -> Self {
        Self { id, plaintext_key }
    }
}

impl From<ClientKeySecret> for RevealedClientKeyData {
    fn from(secret: ClientKeySecret) -> Self {
        Self::new(
            secret.record.id.to_string(),
            secret.expose_for_response().to_owned(),
        )
    }
}

impl fmt::Debug for RevealedClientKeyData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RevealedClientKeyData")
            .field("id", &self.id)
            .field("plaintext_key", &"[REDACTED]")
            .finish()
    }
}

/// Client Key mutation 响应数据
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutatedClientKeyData {
    id: String,
}

impl MutatedClientKeyData {
    /// 构造 mutation 响应
    #[must_use]
    pub fn new(id: String) -> Self {
        Self { id }
    }
}

impl From<ClientKeyMutation> for MutatedClientKeyData {
    fn from(mutation: ClientKeyMutation) -> Self {
        Self::new(mutation.id.to_string())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ClientKeySortField", rename_all = "camelCase")]
enum SortFieldWire {
    Name,
    Enabled,
    CreatedAt,
    LastUsedAt,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "SortDirection", rename_all = "lowercase")]
enum SortDirectionWire {
    Asc,
    Desc,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ClientKeySort", deny_unknown_fields)]
struct CursorSortWire {
    #[serde(with = "SortFieldWire")]
    field: ClientKeySortField,
    #[serde(with = "SortDirectionWire")]
    direction: SortDirection,
}

/// 解码后的 Client Key 游标字段
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientKeyCursorData {
    #[serde(with = "CursorSortWire")]
    pub sort: ClientKeySort,
    #[serde(with = "CursorValueWire")]
    pub value: ClientKeyCursorValue,
    pub id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(
    remote = "ClientKeyCursorValue",
    tag = "kind",
    content = "value",
    rename_all = "camelCase"
)]
enum CursorValueWire {
    Name(String),
    Enabled(bool),
    CreatedAt(DateTime<Utc>),
    LastUsedAt(Option<DateTime<Utc>>),
}

/// 把 owner 游标编码为不透明 wire 值
pub fn encode_client_key_cursor(
    cursor: &ClientKeyCursorData,
) -> Result<String, WireValidationError> {
    validate_client_key_cursor(cursor)?;
    let bytes = serde_json::to_vec(cursor).map_err(|_| WireValidationError::new("cursor"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// 解码并严格校验 Client Key 游标
pub fn decode_client_key_cursor(encoded: &str) -> Result<ClientKeyCursorData, WireValidationError> {
    if encoded.is_empty() || encoded.len() > MAX_CURSOR_BYTES {
        return Err(WireValidationError::new("cursor"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| WireValidationError::new("cursor"))?;
    let cursor: ClientKeyCursorData =
        serde_json::from_slice(&bytes).map_err(|_| WireValidationError::new("cursor"))?;
    validate_client_key_cursor(&cursor)?;
    Ok(cursor)
}

fn validate_client_key_cursor(cursor: &ClientKeyCursorData) -> Result<(), WireValidationError> {
    validate_required_text(&cursor.id, "cursor")?;
    cursor
        .value
        .validate_for(cursor.sort.field)
        .map_err(|_| WireValidationError::new("cursor"))
}

fn domain_cursor(cursor: ClientKeyCursorData) -> Result<ClientKeyCursor, WireValidationError> {
    Ok(ClientKeyCursor {
        sort: cursor.sort,
        value: cursor.value,
        id: client_key_id(cursor.id, "cursor")?,
    })
}

fn wire_cursor(cursor: ClientKeyCursor) -> ClientKeyCursorData {
    ClientKeyCursorData {
        sort: cursor.sort,
        value: cursor.value,
        id: cursor.id.to_string(),
    }
}

fn stored_key_id(value: String) -> Result<ClientApiKeyId, WireValidationError> {
    ClientApiKeyId::new(value).map_err(|_| WireValidationError::problem("id", KeyError::NotFound))
}

fn client_key_id(
    value: String,
    field: &'static str,
) -> Result<ClientApiKeyId, WireValidationError> {
    ClientApiKeyId::new(value).map_err(|_| WireValidationError::new(field))
}

fn validate_limit(value: u64, field: &'static str) -> Result<(), WireValidationError> {
    if i64::try_from(value).is_err() {
        return Err(WireValidationError::new(field));
    }
    Ok(())
}

fn normalize_request_profile_overrides(
    profiles: ProviderRequestProfileOverrides,
) -> Result<gateway_admin::model::client_keys::ProviderRequestProfileOverrides, WireValidationError>
{
    profiles
        .into_iter()
        .map(|(provider, profile)| {
            Ok((
                ProviderKind::new(provider)
                    .map_err(|_| WireValidationError::new("providerRequestProfileOverrides"))?,
                gateway_core::account::OpaqueProviderData::new(profile),
            ))
        })
        .collect()
}

fn normalize_request_profile_override_updates(
    profiles: ProviderRequestProfileOverrideUpdates,
) -> Result<
    gateway_admin::model::client_keys::ProviderRequestProfileOverrideUpdates,
    WireValidationError,
> {
    profiles
        .into_iter()
        .map(|(provider, profile)| {
            Ok((
                ProviderKind::new(provider)
                    .map_err(|_| WireValidationError::new("providerRequestProfileOverrides"))?,
                profile.map(gateway_core::account::OpaqueProviderData::new),
            ))
        })
        .collect()
}

fn validate_required_text(value: &str, field: &'static str) -> Result<(), WireValidationError> {
    if value.trim().is_empty() {
        return Err(WireValidationError::required(field));
    }
    Ok(())
}

fn validate_group_ids(values: Vec<String>) -> Result<Vec<AccountGroupId>, WireValidationError> {
    let groups = values
        .into_iter()
        .map(|value| AccountGroupId::new(value).map_err(|_| WireValidationError::new("groupIds")))
        .collect::<Result<Vec<_>, _>>()?;
    gateway_admin::model::client_keys::validate_group_ids(&groups)
        .map_err(|_| WireValidationError::new("groupIds"))?;
    Ok(groups)
}

fn validate_optional_text(
    value: Option<&str>,
    field: &'static str,
) -> Result<(), WireValidationError> {
    if value.is_some_and(|value| value.trim().is_empty()) {
        return Err(WireValidationError::required(field));
    }
    Ok(())
}

/// 构造固定 GET/POST 且 ID 仅位于 query/body 的 Client API Key 路由
pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new()
        .merge(super::client_key_usage::router::<S>())
        .route(LIST_CLIENT_KEYS_PATH, get(list_client_keys::<S>))
        .route(
            LIST_CLIENT_KEY_OPTIONS_PATH,
            get(list_client_key_options::<S>),
        )
        .route(
            BATCH_UPDATE_CLIENT_KEYS_PATH,
            post(batch_update_client_keys::<S>),
        )
        .route(CREATE_CLIENT_KEY_PATH, post(create_client_key::<S>))
        .route(REVEAL_CLIENT_KEY_PATH, get(reveal_client_key::<S>))
        .route(
            RESET_CLIENT_KEY_BUDGET_PATH,
            post(reset_client_key_budget::<S>),
        )
        .route(UPDATE_CLIENT_KEY_PATH, post(update_client_key::<S>))
        .route(DISABLE_CLIENT_KEY_PATH, post(disable_client_key::<S>))
        .route(ENABLE_CLIENT_KEY_PATH, post(enable_client_key::<S>))
        .route(DELETE_CLIENT_KEYS_PATH, post(delete_client_keys::<S>))
}

const LIST_CLIENT_KEY_OPTIONS_PATH: &str = "/api/admin/client-keys/options";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_CLIENT_KEY_OPTIONS_PATH, params(ListClientKeyOptionsQuery),
    responses((status = 200, body = ClientKeyOptionsData))
))]
async fn list_client_key_options<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ListClientKeyOptionsQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let page = state
        .admin_services()
        .client_keys()
        .list_options(query.into_command()?)
        .await?;
    let data = ClientKeyOptionsData {
        items: page
            .items
            .into_iter()
            .map(|item| ClientKeyOptionView {
                id: item.id.to_string(),
                name: item.name,
                prefix: item.prefix,
                enabled: item.enabled,
            })
            .collect(),
        next_cursor: encode_next_cursor(page.next_cursor).map_err(|_| CommonError::Internal)?,
    };
    Ok(AdminResponse::new(StatusCode::OK, data))
}

const LIST_CLIENT_KEYS_PATH: &str = "/api/admin/client-keys";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = LIST_CLIENT_KEYS_PATH, params(ListClientKeysQuery),
    responses((status = 200, body = ClientKeyListData))
))]
async fn list_client_keys<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ListClientKeysQuery>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let time = crate::time::TimePresenter::new(state.admin_services().timezone());
    let result = state
        .admin_services()
        .client_keys()
        .list(query.into_command()?)
        .await?;
    let data = ClientKeyListData::try_from((result, time)).map_err(|_| CommonError::Internal)?;
    Ok(AdminResponse::new(StatusCode::OK, data))
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchUpdateClientKeysRequest {
    ids: Vec<String>,
    group_ids: Option<Vec<String>>,
    enabled: Option<bool>,
    max_concurrency: Option<u64>,
    requests_per_minute: Option<u64>,
    daily_limit_usd: Option<String>,
    weekly_limit_usd: Option<String>,
    peer_sharing: Option<gateway_admin::model::client_keys::ClientPeerSharingPatch>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, Option<BTreeMap<String, serde_json::Value>>>))]
    provider_request_profile_overrides: ProviderRequestProfileOverrideUpdates,
    installation_seed: Option<String>,
}

impl BatchUpdateClientKeysRequest {
    /// 复用单把密钥的字段校验，缺省和显式零值分别保留
    pub fn into_command(self) -> Result<BatchUpdateClientKeys, WireValidationError> {
        if let Some(limit) = self.max_concurrency {
            validate_limit(limit, "maxConcurrency")?;
        }
        if let Some(limit) = self.requests_per_minute {
            validate_limit(limit, "requestsPerMinute")?;
        }
        let installation_seed = self
            .installation_seed
            .map(|value| {
                if value.len() != uuid::fmt::Hyphenated::LENGTH {
                    return Err(WireValidationError::new("installationSeed"));
                }
                uuid::Uuid::try_parse(&value)
                    .map_err(|_| WireValidationError::new("installationSeed"))
            })
            .transpose()?;
        Ok(BatchUpdateClientKeys {
            ids: self
                .ids
                .into_iter()
                .map(|id| client_key_id(id, "ids"))
                .collect::<Result<_, _>>()?,
            group_ids: self.group_ids.map(validate_group_ids).transpose()?,
            enabled: self.enabled,
            max_concurrency: self.max_concurrency,
            requests_per_minute: self.requests_per_minute,
            daily_limit_usd: parse_budget(self.daily_limit_usd, "dailyLimitUsd")?,
            weekly_limit_usd: parse_budget(self.weekly_limit_usd, "weeklyLimitUsd")?,
            peer_sharing: self.peer_sharing.unwrap_or_default(),
            request_profile_override_updates: normalize_request_profile_override_updates(
                self.provider_request_profile_overrides,
            )?,
            installation_seed,
        })
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchUpdatedClientKeysData {
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    config_revision: gateway_admin::model::Revision,
    updated: usize,
}

const BATCH_UPDATE_CLIENT_KEYS_PATH: &str = "/api/admin/client-keys/batch-update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = BATCH_UPDATE_CLIENT_KEYS_PATH, request_body = BatchUpdateClientKeysRequest,
    responses((status = 200, body = BatchUpdatedClientKeysData))
))]
async fn batch_update_client_keys<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(request): AdminJson<BatchUpdateClientKeysRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let command = request.into_command()?;
    let updated = command.ids.len();
    let config_revision = state
        .admin_services()
        .client_keys()
        .batch_update(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        BatchUpdatedClientKeysData {
            config_revision,
            updated,
        },
    ))
}

const CREATE_CLIENT_KEY_PATH: &str = "/api/admin/client-keys/create";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = CREATE_CLIENT_KEY_PATH, request_body = CreateClientKeyRequest,
    responses(
        (status = 201, body = CreatedClientKeyData),
        (status = 409, description = "名称或密钥冲突", body = gateway_admin::model::problem::Problem, content_type = "application/problem+json")
    )
))]
async fn create_client_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(payload): AdminJson<CreateClientKeyRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let command = payload.into_command()?;
    let result = state
        .admin_services()
        .client_keys()
        .create(&auth.context().mutation_context(), command)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::CREATED,
        CreatedClientKeyData::from(result),
    ))
}

const REVEAL_CLIENT_KEY_PATH: &str = "/api/admin/client-keys/reveal";

#[cfg_attr(feature = "openapi", utoipa::path(
    get, path = REVEAL_CLIENT_KEY_PATH, params(ClientKeyIdQuery),
    responses((status = 200, body = RevealedClientKeyData))
))]
async fn reveal_client_key<S>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<ClientKeyIdQuery>,
) -> Result<Response, AdminError>
where
    S: SessionState + Send + Sync,
{
    let id = query.into_domain_id()?;
    let result = state.admin_services().client_keys().reveal(&id).await?;
    let mut response =
        AdminResponse::new(StatusCode::OK, RevealedClientKeyData::from(result)).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

const UPDATE_CLIENT_KEY_PATH: &str = "/api/admin/client-keys/update";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = UPDATE_CLIENT_KEY_PATH, request_body = UpdateClientKeyRequest,
    responses(
        (status = 200, body = MutatedClientKeyData),
        (status = 409, description = "名称冲突", body = gateway_admin::model::problem::Problem, content_type = "application/problem+json")
    )
))]
async fn update_client_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(payload): AdminJson<UpdateClientKeyRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let command = payload.into_command()?;
    mutation_response(
        state
            .admin_services()
            .client_keys()
            .update(&auth.context().mutation_context(), command)
            .await,
    )
}

const RESET_CLIENT_KEY_BUDGET_PATH: &str = "/api/admin/client-keys/reset-budget";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = RESET_CLIENT_KEY_BUDGET_PATH, request_body = ResetClientKeyBudgetRequest,
    responses((status = 200, body = MutatedClientKeyData))
))]
async fn reset_client_key_budget<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(payload): AdminJson<ResetClientKeyBudgetRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let id = state
        .admin_services()
        .client_keys()
        .reset_budget(
            &auth.context().mutation_context(),
            payload.into_command()?,
            gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin::Admin,
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        MutatedClientKeyData::new(id.as_str().to_owned()),
    ))
}

const DISABLE_CLIENT_KEY_PATH: &str = "/api/admin/client-keys/disable";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DISABLE_CLIENT_KEY_PATH, request_body = ClientKeyMutationRequest,
    responses((status = 200, body = MutatedClientKeyData))
))]
async fn disable_client_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(payload): AdminJson<ClientKeyMutationRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let id = payload.into_domain_id()?;
    mutation_response(
        state
            .admin_services()
            .client_keys()
            .set_enabled(
                &auth.context().mutation_context(),
                SetClientKeyEnabled { id, enabled: false },
            )
            .await,
    )
}

const ENABLE_CLIENT_KEY_PATH: &str = "/api/admin/client-keys/enable";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = ENABLE_CLIENT_KEY_PATH, request_body = ClientKeyMutationRequest,
    responses((status = 200, body = MutatedClientKeyData))
))]
async fn enable_client_key<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(payload): AdminJson<ClientKeyMutationRequest>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let id = payload.into_domain_id()?;
    mutation_response(
        state
            .admin_services()
            .client_keys()
            .set_enabled(
                &auth.context().mutation_context(),
                SetClientKeyEnabled { id, enabled: true },
            )
            .await,
    )
}

const DELETE_CLIENT_KEYS_PATH: &str = "/api/admin/client-keys/delete";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = DELETE_CLIENT_KEYS_PATH, request_body = Vec<String>,
    responses((status = 200, body = super::wire::BatchResponse<ConfigRevisionData>))
))]
async fn delete_client_keys<S: SessionState + Send + Sync>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(ids): AdminJson<Vec<String>>,
) -> Result<impl IntoResponse, AdminError> {
    let commands = ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| {
            ClientKeyMutationRequest { id }
                .into_domain_id()
                .map(|id| DeleteClientKey { id })
                .map_err(|error| error.at_item(ArrayItem::Scalar(index)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let results = state
        .admin_services()
        .client_keys()
        .delete_batch(&auth.context().mutation_context(), commands)
        .await?;
    Ok(super::wire::batch_response(results, |config_revision| {
        ConfigRevisionData { config_revision }
    }))
}

fn mutation_response(
    result: Result<ClientKeyMutation, gateway_admin::model::AdminError>,
) -> Result<AdminResponse<MutatedClientKeyData>, AdminError> {
    let data = result?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        MutatedClientKeyData::from(data),
    ))
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(
        list_client_keys,
        list_client_key_options,
        create_client_key,
        update_client_key,
        batch_update_client_keys,
        reveal_client_key,
        reset_client_key_budget,
        enable_client_key,
        disable_client_key,
        delete_client_keys
    ))]
    struct Api;
    <Api as utoipa::OpenApi>::openapi()
}
