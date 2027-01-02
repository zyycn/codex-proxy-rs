//! 管理端账号目录的 HTTP 合同、凭据动作、路由处理与安全响应投影

use std::{collections::BTreeSet, convert::Infallible, fmt};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt as _};
use gateway_admin::model::{
    accounts::{
        AccountConcurrencyLimit, AccountConnectionTestEvent as DomainConnectionTestEvent,
        AccountCost, AccountGroupFilter, AccountListQuery, AccountModelUsage, AccountSort,
        AccountSortField, AccountStatus as DomainAccountStatus, AccountUpdateResult, AccountUsage,
        AccountWeight, AccountsUpdateResult, BatchUpdateAccounts, SortDirection, UpdateAccount,
    },
    provider_credentials::{
        AccountDirectoryItem, AccountDirectoryPage, AccountExportBundle, AccountPersonalInfo,
        AccountRefreshResult, AccountUsagePeriod, AuthorizationStarted, CompleteAuthorization,
        ConsumeProviderResetCredit, CredentialImportResult, CredentialMutation,
        CredentialMutationResult, ImportCredentials, ProviderDocument,
        ProviderModelCatalogDocument, ProviderModels, ProviderProfileActivityInsights,
        ProviderProfileAvatar, ProviderProfileDailyUsage, ProviderProfileInvocation,
        ProviderProfileStatistics, ProviderProfileStatisticsSummary, ProviderQuota,
        ProviderQuotaWindow, ProviderResetCredit, ProviderResetCreditResult, ProviderResetCredits,
        ProviderSubscription, RotateCredential, StartAuthorization,
    },
};
use gateway_core::{
    account::{OpaqueProviderData, ProviderAccountId},
    routing::{AccountGroupId, ProviderKind, UpstreamModelId},
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use uuid::{Uuid, Version};

use super::presenter::{
    format_compact_number, format_decimal_currency, format_number, format_percentage,
};
use super::{
    AdminAuth, AdminError, AdminJson, AdminQuery, AdminResponse, PageMeta, WireValidationError,
};

const MAX_SEARCH_BYTES: usize = 256;
const MAX_ID_BYTES: usize = 256;
const MAX_IMPORT_DATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_CALLBACK_URL_BYTES: usize = 64 * 1024;
const MAX_ACCOUNT_GROUP_BATCH: usize = 1000;
const MAX_AVATAR_VERSION_BYTES: usize = 32;

mod concurrency;
mod credentials;
mod devices;
mod handlers;
mod import_tasks;
mod presenter;
mod schedules;
mod upstream_info;
mod wire;

pub use credentials::*;
pub use handlers::{profile_avatar_response, router};
pub(super) use presenter::quota_window_view;
pub(crate) use upstream_info::view as upstream_info_view;
pub use upstream_info::{AccountQuotaAmountView, AccountUpstreamInfoView};
pub use wire::*;

use credentials::{
    parse_account_weight, parse_concurrency_limit, provider_document_value, require_account_id,
    validate_wire_group_ids,
};
use presenter::*;
use wire::BatchUpdatedAccountsData;

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    use utoipa::OpenApi as _;

    #[derive(utoipa::OpenApi)]
    #[openapi(paths(
        concurrency::account_concurrency,
        handlers::list_accounts,
        handlers::account_detail,
        handlers::export_accounts,
        handlers::import_accounts,
        handlers::refresh_account,
        handlers::recover_account,
        handlers::update_account,
        handlers::delete_accounts,
        handlers::batch_update_accounts,
        handlers::account_quota,
        handlers::account_subscription,
        handlers::account_personal_info,
        handlers::account_quota_forecast,
        handlers::account_profile_avatar,
        handlers::account_reset_credit_automation,
        handlers::set_account_reset_credit_automation,
        handlers::account_reset_credits,
        handlers::consume_account_reset_credit,
        handlers::refresh_account_quota,
        handlers::account_models,
        handlers::account_model_catalog,
        handlers::refresh_account_models,
        handlers::test_account_connection,
        handlers::start_account_authorization,
        handlers::complete_account_authorization
    ))]
    struct AccountsApi;

    let mut api = AccountsApi::openapi();
    api.merge(devices::openapi());
    api.merge(import_tasks::openapi());
    api.merge(schedules::openapi());
    api
}
