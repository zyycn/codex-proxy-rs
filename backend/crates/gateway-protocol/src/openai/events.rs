//! 从 OpenAI 事件与响应头提取用量、额度和重试事实

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sse::{SseError, parse_sse_events};

/// 从 Codex/OpenAI usage 结构中提取出的标准化 token 用量
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// 输入 token 数
    pub input_tokens: u64,
    /// 输出 token 数
    pub output_tokens: u64,
    /// 命中缓存的输入 token 数
    pub cached_input_tokens: u64,
    /// 写入 prompt cache 的输入 token 数
    pub cache_write_input_tokens: u64,
    /// 输出 token 中的 reasoning token 数
    pub reasoning_output_tokens: u64,
    /// 图片工具输入 token 数
    pub image_input_tokens: u64,
    /// 图片工具输出 token 数
    pub image_output_tokens: u64,
    /// 主模型总 token 数，不包含图片工具 token
    pub total_tokens: u64,
}

/// 从单个 JSON 响应体中提取用量
///
/// 该函数同时支持 Codex usage 结构和 OpenAI usage 结构
pub fn extract_usage(body: &Value) -> Option<TokenUsage> {
    let usage = body.get("usage").unwrap_or(body);
    if !usage.is_object() {
        return None;
    }

    let input_tokens = number_field(usage, "input_tokens")
        .or_else(|| number_field(usage, "prompt_tokens"))
        .unwrap_or_default();
    let output_tokens = number_field(usage, "output_tokens")
        .or_else(|| number_field(usage, "completion_tokens"))
        .unwrap_or_default();
    let cached_input_tokens =
        nested_number_field(usage, &["input_tokens_details", "cached_tokens"])
            .or_else(|| nested_number_field(usage, &["prompt_tokens_details", "cached_tokens"]))
            .or_else(|| number_field(usage, "cached_tokens"))
            .unwrap_or_default();
    let cache_write_input_tokens =
        nested_number_field(usage, &["input_tokens_details", "cache_write_tokens"])
            .or_else(|| {
                nested_number_field(usage, &["prompt_tokens_details", "cache_write_tokens"])
            })
            .or_else(|| number_field(usage, "cache_write_tokens"))
            .unwrap_or_default();
    let reasoning_output_tokens =
        nested_number_field(usage, &["output_tokens_details", "reasoning_tokens"])
            .or_else(|| {
                nested_number_field(usage, &["completion_tokens_details", "reasoning_tokens"])
            })
            .or_else(|| number_field(usage, "reasoning_tokens"))
            .unwrap_or_default();
    let image_input_tokens =
        nested_number_field(body, &["tool_usage", "image_gen", "input_tokens"]).unwrap_or_default();
    let image_output_tokens =
        nested_number_field(body, &["tool_usage", "image_gen", "output_tokens"])
            .unwrap_or_default();
    let total_tokens = number_field(usage, "total_tokens")
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    let has_usage = [
        "input_tokens",
        "output_tokens",
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "total_tokens",
    ]
    .iter()
    .any(|field| usage.get(*field).is_some())
        || usage.get("input_tokens_details").is_some()
        || usage.get("prompt_tokens_details").is_some()
        || usage.get("output_tokens_details").is_some()
        || usage.get("completion_tokens_details").is_some()
        || image_input_tokens > 0
        || image_output_tokens > 0;

    has_usage.then_some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        reasoning_output_tokens,
        image_input_tokens,
        image_output_tokens,
        total_tokens,
    })
}

/// 校验计价所需的 token 字段，拒绝缺失、非法、溢出或不一致的数值
///
/// 用量提取允许缺失字段补零；计价必须额外确认这些零值有明确的上游事实
#[must_use]
pub fn billable_usage_is_complete(response: &Value, usage: TokenUsage) -> bool {
    let Some(raw) = response.get("usage").filter(|value| value.is_object()) else {
        return false;
    };
    let input = raw
        .get("input_tokens")
        .or_else(|| raw.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output = raw
        .get("output_tokens")
        .or_else(|| raw.get("completion_tokens"))
        .and_then(Value::as_u64);
    let cached = raw
        .pointer("/input_tokens_details/cached_tokens")
        .or_else(|| raw.pointer("/prompt_tokens_details/cached_tokens"))
        .or_else(|| raw.get("cached_tokens"));
    let cached = match cached {
        Some(value) => value.as_u64(),
        None => Some(0),
    };
    let written = raw
        .pointer("/input_tokens_details/cache_write_tokens")
        .or_else(|| raw.pointer("/prompt_tokens_details/cache_write_tokens"))
        .or_else(|| raw.get("cache_write_tokens"));
    let written = match written {
        Some(value) => value.as_u64(),
        None => Some(0),
    };
    let total = usage.input_tokens.checked_add(usage.output_tokens);

    input == Some(usage.input_tokens)
        && output == Some(usage.output_tokens)
        && cached == Some(usage.cached_input_tokens)
        && written == Some(usage.cache_write_input_tokens)
        && usage
            .cached_input_tokens
            .checked_add(usage.cache_write_input_tokens)
            .is_some_and(|cached| cached <= usage.input_tokens)
        && total == Some(usage.total_tokens)
        && raw
            .get("total_tokens")
            .is_none_or(|value| value.as_u64() == total)
}

/// 从完整 SSE 文本中提取最终可见用量
///
/// 如果存在 `response.completed` 的 usage，则优先返回它；否则回退到最后一条
/// 可见 usage 事件
///
/// # Errors
///
/// 当输入不是合法 SSE 流时，返回 [`SseError`]
pub fn extract_sse_usage(body: &str) -> Result<Option<TokenUsage>, SseError> {
    let events = parse_sse_events(body)?;
    let mut fallback_usage: Option<TokenUsage> = None;

    for event in events {
        if event.data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        let event_usage = value
            .get("response")
            .and_then(extract_usage)
            .or_else(|| extract_usage(&value));
        if let Some(event_usage) = event_usage {
            if event.event.as_deref() == Some("response.completed") {
                return Ok(Some(event_usage));
            }
            fallback_usage = Some(event_usage);
        }
    }

    Ok(fallback_usage)
}

/// 从上游错误响应体中提取 retry-after 秒数
///
/// 支持结构化的 `resets_in_seconds` / `resets_at`，也支持官方错误消息里的
/// `try again in 11.054s` / `try again in 28ms` 文本
pub fn retry_after_seconds_from_body(body: &str) -> Option<u64> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    retry_after_seconds_from_value(&value)
}

/// 从已解析的上游错误事件中提取重试秒数，不做业务错误分类
pub fn retry_after_seconds_from_value(value: &Value) -> Option<u64> {
    let error = value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
        .unwrap_or(value);
    retry_after_header(error)
        .or_else(|| retry_after_header(value))
        .map(|(_, seconds)| seconds)
        .or_else(|| retry_after_seconds_field(error))
        .or_else(|| {
            error
                .get("resets_in_seconds")
                .and_then(positive_u64)
                .filter(|seconds| *seconds > 0)
        })
        .or_else(|| retry_after_seconds_from_resets_at(error))
        .or_else(|| retry_after_seconds_field(value))
        .or_else(|| retry_after_seconds_from_rate_limit_message(error))
}

fn retry_after_seconds_field(value: &Value) -> Option<u64> {
    value
        .get("retry_after_seconds")
        .or_else(|| value.get("retry_after"))
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
        })
        .filter(|seconds| *seconds > 0)
}

/// 同时保留原始头值与解析秒数，供事件转换和重试观测共用官方头部规则
pub(super) fn retry_after_header(value: &Value) -> Option<(&Value, u64)> {
    let (value, header) = event_header(value, "retry-after")?;
    let seconds = crate::http::parse_retry_after_seconds(header.to_str().ok()?)?;
    Some((value, seconds))
}

/// 从客户端可见的错误事件读取指定头，嵌套错误优先于事件头
pub fn error_event_header(event: &Value, name: &str) -> Option<http::HeaderValue> {
    let error = event
        .pointer("/response/error")
        .or_else(|| event.get("error"));
    error
        .and_then(|error| event_header(error, name))
        .or_else(|| event_header(event, name))
        .map(|(_, header)| header)
}

pub(super) fn event_header<'a>(
    value: &'a Value,
    wanted: &str,
) -> Option<(&'a Value, http::HeaderValue)> {
    let headers = value.get("headers")?.as_object()?;
    // 官方先按 HTTP 头值校验，再覆盖大小写不同的同名头；最后才解释重试时间
    // 合法但无法解析为时间的末项也会覆盖前值，非法头值和数组不参与覆盖
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
        .filter_map(|(_, value)| {
            let header = match value {
                Value::String(value) => http::HeaderValue::from_str(value).ok(),
                Value::Number(_) | Value::Bool(_) => {
                    http::HeaderValue::from_str(&value.to_string()).ok()
                }
                Value::Null | Value::Array(_) | Value::Object(_) => None,
            }?;
            Some((value, header))
        })
        .next_back()
}

/// 判断上游错误是否携带 `x-retry-metadata: NO_MORE_RETRY`
///
/// 读取位置与 Retry-After 相同：优先错误对象的 headers，再看事件自身的 headers
/// 只承认这一明确信号，其他取值、数组和非字符串都不构成该事实
pub fn upstream_no_more_retry(value: &Value) -> bool {
    let error = value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
        .unwrap_or(value);
    no_more_retry_headers(error) || no_more_retry_headers(value)
}

/// 从上游错误正文判断是否声明不再重试当前账号
pub fn upstream_no_more_retry_from_body(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|value| upstream_no_more_retry(&value))
}

fn no_more_retry_headers(value: &Value) -> bool {
    value
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("x-retry-metadata")
                    && value
                        .as_str()
                        .is_some_and(|value| value.trim().eq_ignore_ascii_case("NO_MORE_RETRY"))
            })
        })
}

/// 标准化的单个限流窗口
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitWindow {
    /// 已使用百分比
    pub used_percent: f64,
    /// 窗口分钟数
    pub window_minutes: Option<u64>,
    /// 重置时间戳
    pub reset_at: Option<i64>,
}

/// 限流项键的来源
///
/// HTTP headers 和事件里的 `metered_limit_name` 提供稳定 `limit_id`；
/// WebSocket `additional_rate_limits` 在部分协议版本里只以可读名称为 map key，
/// 此时必须由持久化层用既有名称元数据解析，不能把名称误当成稳定 ID
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitKeySource {
    LimitId,
    LimitName,
}

/// 单个计量项的限流信息
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitDetails {
    /// 稳定的计量项 ID
    pub limit_id: String,
    /// [`limit_id`](Self::limit_id) 是稳定 ID，还是名称生成的临时解析键
    pub key_source: RateLimitKeySource,
    /// 上游提供的可读名称
    pub limit_name: Option<String>,
    /// 当前请求是否被允许
    pub allowed: Option<bool>,
    /// 当前窗口是否已经触顶
    pub limit_reached: Option<bool>,
    /// 主限流窗口
    pub primary: Option<RateLimitWindow>,
    /// 次级限流窗口
    pub secondary: Option<RateLimitWindow>,
}

/// 上游账户的 credits 快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditsSnapshot {
    // 缺少点数标记时保留未知，不能误判上游明确拒绝
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    pub balance: Option<String>,
}

/// 从 header 或内部事件中解析出的完整限流状态
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedRateLimits {
    /// 以标准化 limit ID 为键的全部计量项
    pub limits: BTreeMap<String, RateLimitDetails>,
    /// 当前响应对应的计量项 ID
    pub active_limit: Option<String>,
    pub credits: Option<CreditsSnapshot>,
    pub spend_control_reached: Option<bool>,
    pub overage_limit_reached: Option<bool>,
    pub plan_type: Option<String>,
    pub promo_message: Option<String>,
    pub rate_limit_reached_type: Option<String>,
}

/// 从响应头对中解析限流信息
pub fn parse_rate_limit_headers(headers: &[(String, String)]) -> Option<ParsedRateLimits> {
    let mut normalized = BTreeMap::new();
    for (name, value) in headers {
        normalized.insert(name.to_ascii_lowercase(), value.trim());
    }

    let active_limit = lookup_non_empty(&normalized, "x-codex-active-limit")
        .map(|limit_id| normalize_limit_id(&limit_id));
    let mut limit_ids = normalized
        .keys()
        .filter_map(|name| rate_limit_id_from_header_name(name))
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(active_limit) = &active_limit {
        limit_ids.insert(active_limit.clone());
    }
    limit_ids.insert("codex".to_string());
    let limits = limit_ids
        .into_iter()
        .filter_map(|limit_id| {
            let prefix = format!("x-{}", limit_id.replace('_', "-"));
            parse_details_from_lookup(&normalized, &prefix, &limit_id)
                .map(|details| (limit_id, details))
        })
        .collect::<BTreeMap<_, _>>();
    let credits = parse_credits_from_lookup(&normalized);
    let plan_type = lookup_non_empty(&normalized, "x-codex-plan-type");
    let promo_message = lookup_non_empty(&normalized, "x-codex-promo-message");
    let rate_limit_reached_type = lookup_non_empty(&normalized, "x-codex-rate-limit-reached-type");

    if limits.is_empty()
        && active_limit.is_none()
        && credits.is_none()
        && plan_type.is_none()
        && promo_message.is_none()
        && rate_limit_reached_type.is_none()
    {
        return None;
    }

    Some(ParsedRateLimits {
        limits,
        active_limit,
        credits,
        spend_control_reached: None,
        overage_limit_reached: None,
        plan_type,
        promo_message,
        rate_limit_reached_type,
    })
}

/// Images 端点可能用通用头传递图片窗口，只有图片专属标识才能改变窗口归属
pub fn parse_image_rate_limit_headers(headers: &[(String, String)]) -> Option<ParsedRateLimits> {
    let mut parsed = parse_rate_limit_headers(headers)?;
    if let Some(active) = &parsed.active_limit
        && matches!(active.as_str(), "image_gen" | "imagegen_premium")
        && !parsed.limits.contains_key(active)
        && let Some(mut details) = parsed.limits.remove("codex")
    {
        details.limit_id.clone_from(active);
        parsed.limits.insert(active.clone(), details);
    }
    Some(parsed)
}

/// 判断响应头是否属于可被动同步的限流领域
pub fn is_rate_limit_header_name(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase();
    normalized == "retry-after"
        || normalized.contains("ratelimit")
        || normalized.contains("rate-limit")
        || matches!(
            normalized.as_str(),
            "x-codex-credits-has-credits"
                | "x-codex-credits-unlimited"
                | "x-codex-credits-balance"
                | "x-codex-active-limit"
                | "x-codex-plan-type"
                | "x-codex-promo-message"
                | "x-codex-rate-limit-reached-type"
        )
        || rate_limit_id_from_header_name(&normalized).is_some()
}

/// 判断响应头是否为仅供代理本地观测的 Codex 额度信号
///
/// 这类头会让下游官方 Codex 客户端显示账户额度提示，因此不能穿过账号隔离边界
/// 通用限流头（例如 `retry-after`）和非额度的 Codex 头仍允许下发
pub fn is_codex_quota_header_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "x-codex-credits-has-credits"
            | "x-codex-credits-unlimited"
            | "x-codex-credits-balance"
            | "x-codex-active-limit"
            | "x-codex-plan-type"
            | "x-codex-promo-message"
            | "x-codex-rate-limit-reached-type"
            | "x-codex-primary-over-secondary-limit-percent"
    ) || rate_limit_id_from_header_name(&normalized)
        .is_some_and(|limit_id| limit_id == "codex" || limit_id.starts_with("codex_"))
}

/// 从内部 `codex.rate_limits` 事件中解析限流信息
pub fn parse_rate_limits_event(value: &Value) -> Option<ParsedRateLimits> {
    if value.get("type").and_then(Value::as_str) != Some("codex.rate_limits") {
        return None;
    }

    let explicit_limit_id = top_level_rate_limit_id(value).map(normalize_limit_id);
    let explicit_limit_name = non_empty_string(value, "limit_name");
    let default_limit_id = explicit_limit_id
        .clone()
        .unwrap_or_else(|| "codex".to_string());
    let default_details = value.get("rate_limits").and_then(|details| {
        parse_details_from_object(
            details,
            &default_limit_id,
            explicit_limit_name,
            RateLimitKeySource::LimitId,
        )
    });
    let mut limits = parse_additional_rate_limits(value);
    let matching_additional_ids = default_details
        .as_ref()
        .map(|default| {
            limits
                .iter()
                .filter(|(_, additional)| same_rate_limit_facts(default, additional))
                .map(|(limit_id, _)| limit_id.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // 当前 WebSocket 协议会把活动具名桶同时镜像到顶层 `rate_limits`，但不附
    // `metered_limit_name`
    // 只要 additional 中存在相同事实，顶层就不是 core 桶
    let default_is_additional_alias =
        explicit_limit_id.is_none() && !matching_additional_ids.is_empty();
    if let Some(details) = default_details
        && !default_is_additional_alias
    {
        limits.insert(default_limit_id.clone(), details);
    }
    let credits = value.get("credits").and_then(parse_credits_from_object);
    let spend_control_reached = value
        .pointer("/spend_control/reached")
        .and_then(Value::as_bool);
    let overage_limit_reached = value
        .pointer("/credits/overage_limit_reached")
        .and_then(Value::as_bool);
    let rate_limit_reached_type = value
        .get("rate_limit_reached_type")
        .and_then(|reason| reason.as_str().or_else(|| reason.get("type")?.as_str()))
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .map(ToString::to_string);
    let plan_type = value
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(ToString::to_string);

    if limits.is_empty()
        && credits.is_none()
        && plan_type.is_none()
        && spend_control_reached.is_none()
        && overage_limit_reached.is_none()
        && rate_limit_reached_type.is_none()
    {
        return None;
    }

    let active_limit = explicit_limit_id.or_else(|| match matching_additional_ids.as_slice() {
        [limit_id] => Some(limit_id.clone()),
        [] if !limits.is_empty() => Some(default_limit_id),
        _ => None,
    });
    Some(ParsedRateLimits {
        limits,
        active_limit,
        credits,
        spend_control_reached,
        overage_limit_reached,
        plan_type,
        promo_message: value
            .get("promo_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(ToString::to_string),
        rate_limit_reached_type,
    })
}

/// 从原始 JSON 文本中解析内部 `codex.rate_limits` 事件
pub fn parse_rate_limits_event_raw(raw: &str) -> Option<ParsedRateLimits> {
    // 无 event 行时也要观察额度；类型名只能以原文或 Unicode 转义出现
    if !raw.contains("codex.rate_limits") && !raw.contains("\\u") {
        return None;
    }
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| parse_rate_limits_event(&value))
}

/// 将限流状态转换回内部传输头键值对
pub fn rate_limits_to_header_pairs(rate_limits: &ParsedRateLimits) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(active_limit) = &rate_limits.active_limit {
        headers.push(("x-codex-active-limit".to_string(), active_limit.clone()));
    }
    for details in rate_limits.limits.values() {
        let prefix = format!("x-{}", details.limit_id.replace('_', "-"));
        push_window_headers(&mut headers, &format!("{prefix}-primary"), details.primary);
        push_window_headers(
            &mut headers,
            &format!("{prefix}-secondary"),
            details.secondary,
        );
        if let Some(allowed) = details.allowed {
            headers.push((format!("{prefix}-allowed"), allowed.to_string()));
        }
        if let Some(limit_reached) = details.limit_reached {
            headers.push((format!("{prefix}-limit-reached"), limit_reached.to_string()));
        }
        if let Some(limit_name) = &details.limit_name {
            headers.push((format!("{prefix}-limit-name"), limit_name.clone()));
        }
    }
    if let Some(credits) = &rate_limits.credits {
        if let Some(has_credits) = credits.has_credits {
            headers.push((
                "x-codex-credits-has-credits".to_string(),
                has_credits.to_string(),
            ));
        }
        if let Some(unlimited) = credits.unlimited {
            headers.push((
                "x-codex-credits-unlimited".to_string(),
                unlimited.to_string(),
            ));
        }
        if let Some(balance) = &credits.balance {
            headers.push(("x-codex-credits-balance".to_string(), balance.clone()));
        }
    }
    if let Some(plan_type) = &rate_limits.plan_type {
        headers.push(("x-codex-plan-type".to_string(), plan_type.clone()));
    }
    if let Some(promo_message) = &rate_limits.promo_message {
        headers.push(("x-codex-promo-message".to_string(), promo_message.clone()));
    }
    if let Some(reached_type) = &rate_limits.rate_limit_reached_type {
        headers.push((
            "x-codex-rate-limit-reached-type".to_string(),
            reached_type.clone(),
        ));
    }
    headers
}

fn number_field(value: &Value, field: &str) -> Option<u64> {
    value.get(field)?.as_u64()
}

fn nested_number_field(value: &Value, path: &[&str]) -> Option<u64> {
    let mut current = value;
    for segment in path {
        current = current.get(*segment)?;
    }
    current.as_u64()
}

fn retry_after_seconds_from_resets_at(error: &Value) -> Option<u64> {
    let resets_at = error.get("resets_at").and_then(positive_u64)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    (resets_at > now).then(|| resets_at - now)
}

fn positive_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
        .filter(|value| *value > 0)
}

fn retry_after_seconds_from_rate_limit_message(error: &Value) -> Option<u64> {
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(Value::as_str)?;
    if !matches!(
        code,
        "rate_limit_exceeded"
            | "rate_limit_reached"
            | "usage_limit_reached"
            | "workspace_owner_usage_limit_reached"
            | "workspace_member_usage_limit_reached"
    ) {
        return None;
    }
    let message = error.get("message").and_then(Value::as_str)?;
    parse_try_again_delay_seconds(message)
}

fn parse_try_again_delay_seconds(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let marker = "try again in";
    let offset = lower.find(marker)? + marker.len();
    let remainder = message.get(offset..)?.trim_start();
    let number_end = number_prefix_len(remainder)?;
    let value = remainder.get(..number_end)?.parse::<f64>().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let unit_text = remainder
        .get(number_end..)?
        .trim_start()
        .to_ascii_lowercase();
    let unit = unit_token(&unit_text)?;
    match unit {
        "ms" => positive_seconds_ceil(value / 1000.0),
        "s" | "second" | "seconds" => positive_seconds_ceil(value),
        _ => None,
    }
}

fn number_prefix_len(input: &str) -> Option<usize> {
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut end = 0;
    for (index, ch) in input.char_indices() {
        if ch.is_ascii_digit() {
            seen_digit = true;
            end = index + ch.len_utf8();
        } else if ch == '.' && !seen_dot {
            seen_dot = true;
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    seen_digit.then_some(end)
}

fn unit_token(input: &str) -> Option<&str> {
    let end = input
        .char_indices()
        .find_map(|(index, ch)| (!ch.is_ascii_alphabetic()).then_some(index))
        .unwrap_or(input.len());
    (end > 0).then_some(&input[..end])
}

fn positive_seconds_ceil(seconds: f64) -> Option<u64> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds.ceil())
        .ok()
        .map(|duration| duration.as_secs())
}

fn push_window_headers(
    headers: &mut Vec<(String, String)>,
    prefix: &str,
    window: Option<RateLimitWindow>,
) {
    let Some(window) = window else {
        return;
    };
    headers.push((
        format!("{prefix}-used-percent"),
        window.used_percent.to_string(),
    ));
    if let Some(window_minutes) = window.window_minutes {
        headers.push((
            format!("{prefix}-window-minutes"),
            window_minutes.to_string(),
        ));
    }
    if let Some(reset_at) = window.reset_at {
        headers.push((format!("{prefix}-reset-at"), reset_at.to_string()));
    }
}

fn parse_details_from_lookup(
    headers: &BTreeMap<String, &str>,
    prefix: &str,
    limit_id: &str,
) -> Option<RateLimitDetails> {
    let primary = parse_window_from_lookup(headers, &format!("{prefix}-primary"));
    let secondary = parse_window_from_lookup(headers, &format!("{prefix}-secondary"));
    let limit_name = lookup_non_empty(headers, &format!("{prefix}-limit-name"));
    let allowed = lookup_bool(headers, &format!("{prefix}-allowed"));
    let limit_reached = lookup_bool(headers, &format!("{prefix}-limit-reached"));
    if primary.is_none()
        && secondary.is_none()
        && limit_name.is_none()
        && allowed.is_none()
        && limit_reached.is_none()
    {
        return None;
    }
    Some(RateLimitDetails {
        limit_id: limit_id.to_string(),
        key_source: RateLimitKeySource::LimitId,
        limit_name,
        allowed,
        limit_reached,
        primary,
        secondary,
    })
}

fn rate_limit_id_from_header_name(name: &str) -> Option<String> {
    const SUFFIXES: [&str; 9] = [
        "-primary-used-percent",
        "-primary-window-minutes",
        "-primary-reset-at",
        "-secondary-used-percent",
        "-secondary-window-minutes",
        "-secondary-reset-at",
        "-limit-name",
        "-allowed",
        "-limit-reached",
    ];
    let name = name.strip_prefix("x-")?;
    let raw_id = SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))?;
    (!raw_id.is_empty()).then(|| normalize_limit_id(raw_id))
}

fn parse_credits_from_lookup(headers: &BTreeMap<String, &str>) -> Option<CreditsSnapshot> {
    let has_credits = lookup_bool(headers, "x-codex-credits-has-credits");
    let unlimited = lookup_bool(headers, "x-codex-credits-unlimited");
    has_credits.or(unlimited)?;
    Some(CreditsSnapshot {
        has_credits,
        unlimited,
        balance: lookup_non_empty(headers, "x-codex-credits-balance"),
    })
}

/// 从额度查询或流式事件中提取同一份点数事实，缺失字段不推断为零余额
pub fn parse_credits_from_object(value: &Value) -> Option<CreditsSnapshot> {
    let has_credits = value.get("has_credits").and_then(Value::as_bool);
    let unlimited = value.get("unlimited").and_then(Value::as_bool);
    has_credits.or(unlimited)?;
    Some(CreditsSnapshot {
        has_credits,
        unlimited,
        balance: value.get("balance").and_then(|balance| match balance {
            Value::String(balance) => Some(balance.clone()),
            Value::Number(balance) => Some(balance.to_string()),
            _ => None,
        }),
    })
}

fn lookup_non_empty(headers: &BTreeMap<String, &str>, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn lookup_bool(headers: &BTreeMap<String, &str>, name: &str) -> Option<bool> {
    match headers.get(name)?.trim() {
        "1" => Some(true),
        "0" => Some(false),
        value if value.eq_ignore_ascii_case("true") => Some(true),
        value if value.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

fn parse_window_from_lookup(
    headers: &BTreeMap<String, &str>,
    prefix: &str,
) -> Option<RateLimitWindow> {
    let used_percent = headers
        .get(&format!("{prefix}-used-percent"))
        .and_then(|value| parse_finite_percent(value))?;
    let window_minutes = headers
        .get(&format!("{prefix}-window-minutes"))
        .and_then(|value| parse_positive_u64(value));
    let reset_at = headers
        .get(&format!("{prefix}-reset-at"))
        .and_then(|value| parse_positive_i64(value));

    Some(RateLimitWindow {
        used_percent,
        window_minutes,
        reset_at,
    })
}

fn parse_details_from_object(
    value: &Value,
    limit_id: &str,
    limit_name: Option<String>,
    key_source: RateLimitKeySource,
) -> Option<RateLimitDetails> {
    let primary = value.get("primary").and_then(parse_window_from_object);
    let secondary = value.get("secondary").and_then(parse_window_from_object);
    let allowed = value.get("allowed").and_then(Value::as_bool);
    let limit_reached = value.get("limit_reached").and_then(Value::as_bool);
    if primary.is_none() && secondary.is_none() && allowed.is_none() && limit_reached.is_none() {
        return None;
    }
    Some(RateLimitDetails {
        limit_id: limit_id.to_string(),
        key_source,
        limit_name,
        allowed,
        limit_reached,
        primary,
        secondary,
    })
}

fn parse_window_from_object(value: &Value) -> Option<RateLimitWindow> {
    let used_percent = value
        .get("used_percent")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?;
    let window_minutes = value.get("window_minutes").and_then(value_as_positive_u64);
    let reset_at = value.get("reset_at").and_then(value_as_positive_i64);

    Some(RateLimitWindow {
        used_percent,
        window_minutes,
        reset_at,
    })
}

fn parse_finite_percent(value: &str) -> Option<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn parse_positive_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().filter(|value| *value > 0)
}

fn parse_positive_i64(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|value| *value > 0)
}

fn value_as_positive_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .filter(|value| *value > 0)
        .or_else(|| value.as_i64().and_then(|value| u64::try_from(value).ok()))
        .filter(|value| *value > 0)
}

fn value_as_positive_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|value| *value > 0)
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .filter(|value| *value > 0)
}

fn rate_limit_id(value: &Value) -> Option<&str> {
    value
        .get("metered_limit_name")
        .or_else(|| value.get("limit_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn top_level_rate_limit_id(value: &Value) -> Option<&str> {
    rate_limit_id(value).or_else(|| {
        value
            .get("limit_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn non_empty_string(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn parse_additional_rate_limits(value: &Value) -> BTreeMap<String, RateLimitDetails> {
    value
        .get("additional_rate_limits")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(map_key, value)| {
            let explicit_limit_id = rate_limit_id(value).map(normalize_limit_id);
            let (limit_id, key_source) = explicit_limit_id.map_or_else(
                || (normalize_limit_id(map_key), RateLimitKeySource::LimitName),
                |limit_id| (limit_id, RateLimitKeySource::LimitId),
            );
            let limit_name = non_empty_string(value, "limit_name")
                .or_else(|| Some(map_key.trim().to_owned()).filter(|name| !name.is_empty()));
            parse_details_from_object(value, &limit_id, limit_name, key_source)
                .map(|details| (limit_id, details))
        })
        .collect()
}

fn same_rate_limit_facts(left: &RateLimitDetails, right: &RateLimitDetails) -> bool {
    left.allowed == right.allowed
        && left.limit_reached == right.limit_reached
        && left.primary == right.primary
        && left.secondary == right.secondary
}

fn normalize_limit_id(value: impl AsRef<str>) -> String {
    value.as_ref().trim().to_ascii_lowercase().replace('-', "_")
}
