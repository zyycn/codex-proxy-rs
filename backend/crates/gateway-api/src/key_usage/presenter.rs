//! 用量响应不含凭据；配置响应仅在显式读取时返回当前 Key 的名称与明文

use chrono::{DateTime, Utc};
use gateway_admin::model::{
    client_keys::ClientKeySecret,
    key_usage::{KeyUsageOverview, KeyUsageRecords},
    observability::{
        CostCoverage, CurrencyCost, Granularity, RequestMetrics, RequestOutcome, UsageListRecord,
    },
    system::SystemVersion,
};
use serde::Serialize;

use crate::admin::client_keys::ClientBudgetView;
use crate::admin::observability::{
    BillingView, HealthTimelineView, PageData, TokenDetailsView, billing_view,
    health_timeline_view, usage_list_token_details,
};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageVersionView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct VersionView {
    version: String,
    git_sha: String,
}

pub(super) fn version(version: SystemVersion) -> VersionView {
    // 密钥用户仅查看构建标识，不暴露部署环境、更新状态或内部诊断
    VersionView {
        version: version.version,
        git_sha: version.git_sha,
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageConfigView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConfigView {
    name: String,
    plaintext_key: String,
}

pub(super) fn config(secret: ClientKeySecret) -> ConfigView {
    let plaintext_key = secret.expose_for_response().to_owned();
    ConfigView {
        name: secret.record.name,
        plaintext_key,
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageOverviewView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OverviewView {
    analytics: crate::admin::observability::AnalyticsView,
    as_of: DateTime<Utc>,
    as_of_display: String,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    key: KeyView,
    summary: MetricsView,
    trend: Vec<TrendPointView>,
    health_timeline: HealthTimelineView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageKeyView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyView {
    name: String,
    prefix: String,
    max_concurrency: u64,
    requests_per_minute: u64,
    #[serde(flatten)]
    budget: ClientBudgetView,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageMetricsView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MetricsView {
    requests: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    cost_usd: Option<String>,
    cost_incomplete: bool,
}

fn metrics(value: &RequestMetrics, costs: &[CurrencyCost], coverage: &CostCoverage) -> MetricsView {
    MetricsView {
        requests: value.request_count,
        input_tokens: value.input_tokens,
        output_tokens: value.output_tokens,
        cached_input_tokens: value.cached_input_tokens,
        cache_write_input_tokens: value.cache_write_input_tokens,
        reasoning_output_tokens: value.reasoning_output_tokens,
        total_tokens: value.total_tokens,
        cost_usd: costs
            .iter()
            .find(|cost| cost.currency.eq_ignore_ascii_case("USD"))
            .map(|cost| cost.amount.as_str().to_owned())
            .or_else(|| {
                (value.request_count == coverage.not_billable_count).then(|| "0".to_owned())
            }),
        cost_incomplete: coverage.partial_count > 0 || coverage.unavailable_count > 0,
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageTrendPointView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrendPointView {
    time: DateTime<Utc>,
    bucket_seconds: u32,
    label: String,
    #[serde(flatten)]
    metrics: MetricsView,
}

pub(super) fn overview(value: KeyUsageOverview, time: crate::time::TimePresenter) -> OverviewView {
    let key = value.key;
    OverviewView {
        analytics: crate::admin::observability::analytics_view(
            value.overview.analytics.clone(),
            time,
        ),
        as_of: value.overview.range.end,
        as_of_display: time.time(&value.overview.range.end),
        start_time: value.overview.range.start,
        end_time: value.overview.range.end,
        key: KeyView {
            name: key.name,
            prefix: key.prefix,
            max_concurrency: key.limits.max_concurrency,
            requests_per_minute: key.limits.requests_per_minute,
            budget: ClientBudgetView::new(&key.budget, time),
        },
        summary: metrics(
            &value.overview.requests,
            &value.overview.attempts.costs,
            &value.overview.attempts.cost_coverage,
        ),
        trend: value
            .trend
            .into_iter()
            .map(|point| TrendPointView {
                time: point.bucket_start,
                label: time.label(
                    point.bucket_start,
                    if point.granularity == Granularity::Day {
                        "%m-%d"
                    } else {
                        "%m-%d %H:%M"
                    },
                ),
                bucket_seconds: match point.granularity {
                    Granularity::FifteenMinutes => 900,
                    Granularity::Hour => 3600,
                    Granularity::Day => 86400,
                },
                metrics: metrics(&point.metrics, &point.costs, &point.cost_coverage),
            })
            .collect(),
        health_timeline: health_timeline_view(value.health_timeline, time),
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageRecordView))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RecordView {
    id: String,
    created_at: DateTime<Utc>,
    created_at_display: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    model: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    route: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    reasoning_effort: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    reasoning_preset: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    client_transport: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    upstream_transport: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    token_details: Option<TokenDetailsView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    billing: Option<BillingView>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    latency_ms: Option<u64>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    first_token_latency_ms: Option<u64>,
    latency_details: OutputTimingView,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    client_ip: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    user_agent: Option<String>,
    status: KeyUsageRecordStatus,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    status_code: Option<u16>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum KeyUsageRecordStatus {
    Success,
    Error,
    Incomplete,
    Cancelled,
    Running,
    Unknown,
}

// Key 只查看自身请求的输出时间，不包含账号容量、调度等待等管理侧观测
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = KeyUsageOutputTimingView))]
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutputTimingView {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_api_overhead_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_engine_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_model_ttft_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_model_generation_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    upstream_pre_visible_inference_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    first_event_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    first_reasoning_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(nullable = false))]
    first_text_ms: Option<u64>,
}

fn usage_record(value: UsageListRecord, time: crate::time::TimePresenter) -> RecordView {
    let token_details = [
        value.input_tokens,
        value.output_tokens,
        value.cached_input_tokens,
        value.cache_write_input_tokens,
        value.reasoning_output_tokens,
        value.image_input_tokens,
        value.image_output_tokens,
        value.total_tokens,
    ]
    .iter()
    .any(Option::is_some)
    .then(|| usage_list_token_details(&value));
    let billing = billing_view(value.billing.as_ref());
    RecordView {
        id: value.id,
        created_at: value.started_at,
        created_at_display: time.datetime(&value.started_at),
        model: value.requested_model_id,
        route: Some(value.endpoint),
        reasoning_effort: value.reasoning_effort,
        // Key 日志不公开子代理身份，子代理只展示自身的请求强度
        reasoning_preset: value
            .reasoning_preset
            .filter(|_| value.subagent_kind.is_none()),
        client_transport: Some(value.client_transport),
        upstream_transport: value.upstream_transport,
        token_details,
        billing,
        latency_ms: value.latency_ms,
        first_token_latency_ms: value.first_token_ms,
        latency_details: OutputTimingView {
            upstream_response_ms: value.upstream_response_ms,
            upstream_api_overhead_ms: value.upstream_api_overhead_ms,
            upstream_engine_ms: value.upstream_engine_ms,
            upstream_model_ttft_ms: value.upstream_model_ttft_ms,
            upstream_model_generation_ms: value.upstream_model_generation_ms,
            upstream_pre_visible_inference_ms: value.upstream_pre_visible_inference_ms,
            first_event_ms: value.first_event_ms,
            first_reasoning_ms: value.first_reasoning_ms,
            first_text_ms: value.first_text_ms,
        },
        client_ip: value.client_ip,
        user_agent: value.user_agent,
        status: match value.outcome {
            RequestOutcome::Succeeded => KeyUsageRecordStatus::Success,
            RequestOutcome::Failed => KeyUsageRecordStatus::Error,
            RequestOutcome::Incomplete => KeyUsageRecordStatus::Incomplete,
            RequestOutcome::Cancelled => KeyUsageRecordStatus::Cancelled,
            RequestOutcome::Running => KeyUsageRecordStatus::Running,
            RequestOutcome::Other(_) => KeyUsageRecordStatus::Unknown,
        },
        status_code: value.client_status_code,
    }
}

pub(super) fn records(
    page: KeyUsageRecords,
    time: crate::time::TimePresenter,
) -> PageData<RecordView> {
    PageData {
        items: page
            .items
            .into_iter()
            .map(|value| usage_record(value, time))
            .collect(),
        current_page: page.current_page,
        page_size: page.page_size,
        total: page.total,
    }
}
