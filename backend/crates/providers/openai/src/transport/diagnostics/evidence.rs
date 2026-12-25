//! 从已解析的 Responses 对象提取安全证据，不改变正文或协议处理

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use gateway_core::diagnostics::{
    JsonFingerprint, TraceContext, body_fingerprint, json_fingerprint,
};
use gateway_core::operation::GenerateRequest;
use gateway_protocol::openai::events::extract_usage;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio_util::task::AbortOnDropHandle;

use crate::transport::protocol::responses::CodexResponsesRequest;

const INPUT_ITEM_SAMPLE: usize = 64;
const INPUT_BLOCK_SIZE: usize = 16;
const MAX_INPUT_BLOCKS: usize = 32;
const MAX_FULL_BLOCK_CHECKPOINTS: usize = 64;
const MAX_LOOKAHEAD_DEEP_MISSES: usize = 8;
const INLINE_FINGERPRINT_BUDGET: usize = 128 * 1024;

#[derive(Clone)]
struct ItemCheckpoint {
    full_after: JsonFingerprint,
    group_after: Option<JsonFingerprint>,
}

struct InputEvidence {
    summary: Value,
    item_hashes: Vec<Value>,
    block_hashes: Vec<Value>,
    item_checkpoints: Vec<ItemCheckpoint>,
    block_full_after: Vec<JsonFingerprint>,
}

/// 只在同一次发送和回退期间共享原请求，诊断记录只接收脱敏后的摘要
pub(crate) struct RequestEvidence {
    original: GenerateRequest,
    fields: Map<String, Value>,
    input: InputEvidence,
}

impl RequestEvidence {
    fn new(original: GenerateRequest) -> Self {
        let body = original.protocol_payload().body();
        let fields = field_fingerprints(body, None);
        let input = build_input_evidence(body.get("input"));
        Self {
            original,
            fields,
            input,
        }
    }

    fn original_field(&self, key: &str) -> Option<&Value> {
        self.original.protocol_payload().body().get(key)
    }
}

// 中间件改写后的对象不一定有原始字节，按节点与字符串长度扣减预算，避免为分流再次序列化
fn remaining_inline_budget(budget: usize, value: &Value) -> Option<usize> {
    let budget = budget.checked_sub(size_of::<Value>())?;
    match value {
        Value::Array(items) => items.iter().try_fold(budget, remaining_inline_budget),
        Value::Object(fields) => fields.iter().try_fold(budget, |left, (key, value)| {
            remaining_inline_budget(left.checked_sub(key.len())?, value)
        }),
        Value::String(text) => budget.checked_sub(text.len()),
        Value::Number(number) => budget.checked_sub(number.as_str().len()),
        Value::Null | Value::Bool(_) => Some(budget),
    }
}

pub(crate) async fn record_input(
    trace: &TraceContext,
    request: &GenerateRequest,
) -> Option<Arc<RequestEvidence>> {
    if !trace.is_enabled() {
        return None;
    }
    let inline = request
        .protocol_payload()
        .body()
        .values()
        .try_fold(INLINE_FINGERPRINT_BUDGET, remaining_inline_budget)
        .is_some();
    let evidence = if inline {
        RequestEvidence::new(request.clone())
    } else {
        // 为压缩和网络任务留出 CPU，先取得名额再提交，取消后由已启动的计算持有名额
        static WORKERS: OnceLock<Semaphore> = OnceLock::new();
        let workers = WORKERS.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
            Semaphore::new(cores.div_ceil(2))
        });
        let permit = workers.acquire().await.ok()?;
        let original = request.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            RequestEvidence::new(original)
        });
        let Ok(evidence) = AbortOnDropHandle::new(task).await else {
            trace.record(
                "capture.gap",
                json!({"stage": "provider.request.input", "reason": "fingerprint_task_failed"}),
            );
            return None;
        };
        evidence
    };
    trace.record_evidence(
        "provider.request.input",
        json!({
            "transport": "provider_input",
            "correlation": null,
            "fields": evidence.fields,
            "input": evidence.input.summary,
        }),
    );
    Some(Arc::new(evidence))
}

pub(crate) fn record_outbound(
    trace: &TraceContext,
    stage: &'static str,
    body: &Map<String, Value>,
    transport: &'static str,
    headers: &reqwest::header::HeaderMap,
    source: Option<&RequestEvidence>,
) -> usize {
    if !trace.is_enabled() {
        return 0;
    }
    let correlation = [
        "session_id", "thread_id", "x-codex-session-id", "x-codex-thread-id",
        "x-codex-window-id", "x-codex-turn-state", "x-codex-client-metadata",
    ].into_iter().map(|name| {
        let values = headers.get_all(name);
        (name.to_owned(), json!({
            "values": values.iter().take(4).map(|value| body_fingerprint(value.as_bytes())).collect::<Vec<_>>(),
            "omittedValues": values.iter().count().saturating_sub(4),
        }))
    }).collect::<Map<_, _>>();
    let fields = field_fingerprints(body, source);
    let input = outbound_input_evidence(body.get("input"), source);
    let estimated_bytes = estimate_body_bytes(body, &fields, &input);
    trace.record_evidence(
        stage,
        json!({
            "transport": transport,
            "correlation": correlation,
            "fields": fields,
            "input": input,
        }),
    );
    estimated_bytes
}

fn estimate_body_bytes(
    body: &Map<String, Value>,
    fields: &Map<String, Value>,
    input: &Value,
) -> usize {
    let fingerprint_bytes = |value: &Value| {
        value
            .get("bytes")
            .and_then(Value::as_u64)
            .and_then(|bytes| usize::try_from(bytes).ok())
    };
    let known = fields
        .values()
        .filter_map(fingerprint_bytes)
        .chain(input.get("fingerprint").and_then(fingerprint_bytes))
        .fold(0_usize, usize::saturating_add);
    known.saturating_add(body.len().saturating_mul(32).saturating_add(512))
}

// JSON 对象相等不保证键顺序相同，指纹必须与实际序列化顺序一致
fn same_json(left: &Value, right: &Value) -> bool {
    if std::ptr::eq(left, right) {
        return true;
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ka, va), (kb, vb))| ka == kb && same_json(va, vb))
        }
        (Value::Array(a), Value::Array(b)) => same_items(a, b),
        _ => left == right,
    }
}

fn same_items(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| same_json(a, b))
}

// 在删项或续接裁剪移位后用轻量头部特征筛除无关项，避免大正文陷入平方级递归比较
fn shallow_same_item(left: &Value, right: &Value) -> bool {
    if std::ptr::eq(left, right) {
        return true;
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && ["type", "role", "id", "call_id"]
                    .into_iter()
                    .all(|key| a.get(key) == b.get(key))
                && match (a.get("content"), b.get("content")) {
                    (Some(Value::String(sa)), Some(Value::String(sb))) => sa.len() == sb.len(),
                    (Some(Value::Array(aa)), Some(Value::Array(ab))) => aa.len() == ab.len(),
                    (None, None) | (Some(_), Some(_)) => true,
                    _ => false,
                }
        }
        (Value::String(a), Value::String(b)) => a.len() == b.len(),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len(),
        _ => left == right,
    }
}

fn field_fingerprints(
    body: &Map<String, Value>,
    source: Option<&RequestEvidence>,
) -> Map<String, Value> {
    [
        "model",
        "client_metadata",
        "prompt_cache_key",
        "instructions",
        "tools",
        "reasoning",
        "text",
        "service_tier",
        "tool_choice",
        "parallel_tool_calls",
        "previous_response_id",
    ]
    .into_iter()
    .map(|key| {
        let fingerprint = body.get(key).map_or(Value::Null, |value| {
            source
                .filter(|prior| {
                    prior
                        .original_field(key)
                        .is_some_and(|old| same_json(value, old))
                })
                .map_or_else(
                    || json_fingerprint(value),
                    |prior| prior.fields[key].clone(),
                )
        });
        (key.to_owned(), fingerprint)
    })
    .collect()
}

fn build_input_evidence(input: Option<&Value>) -> InputEvidence {
    let items = input.and_then(Value::as_array);
    let (fingerprint, item_hashes, block_hashes, item_checkpoints, block_full_after) = match items {
        Some(items) => fresh_input_hashes(items, true),
        None => (
            input.map_or(Value::Null, json_fingerprint),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ),
    };
    let summary = format_input_summary(
        items,
        fingerprint,
        item_hashes.clone(),
        block_hashes.clone(),
    );
    InputEvidence {
        summary,
        item_hashes,
        block_hashes,
        item_checkpoints,
        block_full_after,
    }
}

fn outbound_input_evidence(input: Option<&Value>, source: Option<&RequestEvidence>) -> Value {
    let items = input.and_then(Value::as_array);
    let Some(items) = items else {
        if let Some(prior) = source {
            let unchanged = match (prior.original_field("input"), input) {
                (None, None) => true,
                (Some(old), Some(current)) if !old.is_array() => same_json(old, current),
                _ => false,
            };
            if unchanged {
                return prior.input.summary.clone();
            }
        }
        return format_input_summary(
            None,
            input.map_or(Value::Null, json_fingerprint),
            Vec::new(),
            Vec::new(),
        );
    };
    if let Some(prior) = source
        && let Some(old_items) = prior.original_field("input").and_then(Value::as_array)
    {
        let prefix_len = items
            .iter()
            .zip(old_items.as_slice())
            .take_while(|(a, b)| same_json(a, b))
            .count();
        if prefix_len == items.len() && items.len() == old_items.len() {
            return prior.input.summary.clone();
        }
        let (fingerprint, item_hashes, block_hashes) =
            outbound_input_hashes(items, old_items, &prior.input, prefix_len);
        return format_input_summary(Some(items), fingerprint, item_hashes, block_hashes);
    }
    let (fingerprint, item_hashes, block_hashes, _, _) = fresh_input_hashes(items, false);
    format_input_summary(Some(items), fingerprint, item_hashes, block_hashes)
}

fn format_input_summary(
    items: Option<&Vec<Value>>,
    fingerprint: Value,
    item_hashes: Vec<Value>,
    block_hashes: Vec<Value>,
) -> Value {
    // 统计当前阶段的完整数组，增量出站时不补回已省略的历史
    let mut reasoning_items = 0_usize;
    let mut first_reasoning_index = None;
    for (index, item) in items.into_iter().flatten().enumerate() {
        if item.get("type").and_then(Value::as_str) == Some("reasoning") {
            reasoning_items += 1;
            first_reasoning_index.get_or_insert(index);
        }
    }
    // 仅存白名单分类，未知类型不能把客户端提供的标识写入诊断
    let item_kinds = items
        .into_iter()
        .flatten()
        .take(INPUT_ITEM_SAMPLE)
        .map(|item| match item.get("type").and_then(Value::as_str) {
            Some(
                "function_call_output"
                | "custom_tool_call_output"
                | "computer_call_output"
                | "local_shell_call_output"
                | "tool_search_output",
            ) => "tool_result",
            Some("message") => "message",
            None if item.get("role").is_some() => "message",
            _ => "item",
        })
        .collect::<Vec<_>>();
    json!({
        "fingerprint": fingerprint,
        "items": items.map(Vec::len),
        "reasoningItems": items.map(|_| reasoning_items),
        "firstReasoningIndex": first_reasoning_index,
        "itemHashes": item_hashes,
        "itemKinds": item_kinds,
        "blockSize": INPUT_BLOCK_SIZE,
        "blockHashes": block_hashes,
        "omittedItems": items.map(|items| items.len().saturating_sub(INPUT_BLOCK_SIZE * MAX_INPUT_BLOCKS)),
    })
}

// 数组与块使用紧凑 JSON 的分隔符，成员只交给 serde_json 编码一次
fn fresh_input_hashes(
    items: &[Value],
    save_checkpoints: bool,
) -> (
    Value,
    Vec<Value>,
    Vec<Value>,
    Vec<ItemCheckpoint>,
    Vec<JsonFingerprint>,
) {
    let sampled_blocks = items.len() > INPUT_BLOCK_SIZE;
    let mut full = JsonFingerprint::default();
    let mut item_hashes = Vec::with_capacity(items.len().min(INPUT_ITEM_SAMPLE));
    let mut block_hashes = Vec::with_capacity(if items.is_empty() {
        0
    } else if sampled_blocks {
        items.len().div_ceil(INPUT_BLOCK_SIZE).min(MAX_INPUT_BLOCKS)
    } else {
        1
    });
    let mut item_checkpoints = Vec::with_capacity(if save_checkpoints {
        items.len().min(INPUT_ITEM_SAMPLE)
    } else {
        0
    });
    let mut block_full_after = Vec::with_capacity(if save_checkpoints {
        (items.len() / INPUT_BLOCK_SIZE).min(MAX_FULL_BLOCK_CHECKPOINTS)
    } else {
        0
    });
    full.update(b"[");
    for (block_index, block) in items.chunks(INPUT_BLOCK_SIZE).enumerate() {
        // 首块与完整数组共享前导 '[' 与前 16 项字节，直接复用 full 摘要无需重复哈希
        let mut group = (sampled_blocks && (1..MAX_INPUT_BLOCKS).contains(&block_index))
            .then(JsonFingerprint::default);
        if let Some(group) = &mut group {
            group.update(b"[");
        }
        for (offset, item) in block.iter().enumerate() {
            let i = block_index * INPUT_BLOCK_SIZE + offset;
            if i > 0 {
                full.update(b",");
            }
            if offset > 0
                && let Some(group) = &mut group
            {
                group.update(b",");
            }
            let mut single = (i < INPUT_ITEM_SAMPLE).then(JsonFingerprint::default);
            JsonFingerprint::write_json(item, [Some(&mut full), group.as_mut(), single.as_mut()]);
            if let Some(single) = single {
                item_hashes.push(single.finish());
            }
            if save_checkpoints && i < INPUT_ITEM_SAMPLE {
                item_checkpoints.push(ItemCheckpoint {
                    full_after: full.clone(),
                    group_after: group.clone(),
                });
            }
        }
        if save_checkpoints
            && block.len() == INPUT_BLOCK_SIZE
            && block_index < MAX_FULL_BLOCK_CHECKPOINTS
        {
            block_full_after.push(full.clone());
        }
        if sampled_blocks && block_index == 0 {
            let mut first_block = full.clone();
            first_block.update(b"]");
            block_hashes.push(first_block.finish());
        } else if let Some(mut group) = group {
            group.update(b"]");
            block_hashes.push(group.finish());
        }
    }
    full.update(b"]");
    let fingerprint = full.finish();
    if !items.is_empty() && !sampled_blocks {
        block_hashes.push(fingerprint.clone());
    }
    (
        fingerprint,
        item_hashes,
        block_hashes,
        item_checkpoints,
        block_full_after,
    )
}

fn outbound_input_hashes(
    items: &[Value],
    old_items: &[Value],
    prior: &InputEvidence,
    prefix_len: usize,
) -> (Value, Vec<Value>, Vec<Value>) {
    if items.is_empty() {
        return (
            json_fingerprint(&Value::Array(Vec::new())),
            Vec::new(),
            Vec::new(),
        );
    }
    let sampled_blocks = items.len() > INPUT_BLOCK_SIZE;
    let mut full = JsonFingerprint::default();
    let mut item_hashes = Vec::with_capacity(items.len().min(INPUT_ITEM_SAMPLE));
    let mut block_hashes = Vec::with_capacity(if sampled_blocks {
        items.len().div_ceil(INPUT_BLOCK_SIZE).min(MAX_INPUT_BLOCKS)
    } else {
        1
    });

    // 从未改动前缀的已存断点直接恢复累积摘要，跳过前缀的重复序列化与 SHA-256
    let mut start_block = 0_usize;
    let mut start_offset = 0_usize;
    let mut resumed_group: Option<JsonFingerprint> = None;

    if prefix_len == 0 {
        full.update(b"[");
    } else if prefix_len <= prior.item_checkpoints.len() {
        let complete_blocks = prefix_len / INPUT_BLOCK_SIZE;
        let rem = prefix_len % INPUT_BLOCK_SIZE;
        let checkpoint = &prior.item_checkpoints[prefix_len - 1];
        full = checkpoint.full_after.clone();
        item_hashes.extend_from_slice(&prior.item_hashes[..prefix_len]);
        if sampled_blocks {
            block_hashes.extend_from_slice(&prior.block_hashes[..complete_blocks]);
            if complete_blocks > 0 && rem > 0 {
                resumed_group = checkpoint.group_after.clone();
            }
        }
        start_block = complete_blocks;
        start_offset = rem;
    } else {
        let resumable_blocks = (prefix_len / INPUT_BLOCK_SIZE).min(prior.block_full_after.len());
        full = prior.block_full_after[resumable_blocks - 1].clone();
        item_hashes.extend_from_slice(&prior.item_hashes);
        block_hashes
            .extend_from_slice(&prior.block_hashes[..resumable_blocks.min(MAX_INPUT_BLOCKS)]);
        start_block = resumable_blocks;
        start_offset = 0;
    }

    let old_full_blocks = if old_items.len() > INPUT_BLOCK_SIZE {
        (old_items.len() / INPUT_BLOCK_SIZE).min(prior.block_hashes.len())
    } else if old_items.len() == INPUT_BLOCK_SIZE {
        prior.block_hashes.len().min(1)
    } else {
        0
    };
    let mut old_cursor = start_block * INPUT_BLOCK_SIZE + start_offset;
    let mut lookahead_misses = 0_usize;

    for (block_index, block) in items.chunks(INPUT_BLOCK_SIZE).enumerate().skip(start_block) {
        let offset_start = std::mem::take(&mut start_offset);
        let need_block_hash = sampled_blocks && block_index < MAX_INPUT_BLOCKS;
        let matched_old_block =
            if offset_start == 0 && need_block_hash && block.len() == INPUT_BLOCK_SIZE {
                find_matching_old_block(
                    block,
                    old_items,
                    old_full_blocks,
                    old_cursor,
                    prefix_len,
                    block_index * INPUT_BLOCK_SIZE,
                    &mut lookahead_misses,
                )
            } else {
                None
            };

        let mut group = if let Some(group) = resumed_group.take() {
            Some(group)
        } else if need_block_hash && block_index > 0 && matched_old_block.is_none() {
            let mut group = JsonFingerprint::default();
            group.update(b"[");
            Some(group)
        } else {
            None
        };

        if let Some(old_block_index) = matched_old_block {
            let old_base = old_block_index * INPUT_BLOCK_SIZE;
            for (offset, item) in block.iter().enumerate() {
                let i = block_index * INPUT_BLOCK_SIZE + offset;
                if i > 0 {
                    full.update(b",");
                }
                let old_i = old_base + offset;
                let cached_item = (i < INPUT_ITEM_SAMPLE && old_i < prior.item_hashes.len())
                    .then(|| prior.item_hashes[old_i].clone());
                let mut single =
                    (i < INPUT_ITEM_SAMPLE && cached_item.is_none()).then(JsonFingerprint::default);
                JsonFingerprint::write_json(item, [Some(&mut full), None, single.as_mut()]);
                if let Some(single) = single {
                    item_hashes.push(single.finish());
                } else if let Some(cached) = cached_item {
                    item_hashes.push(cached);
                }
            }
            block_hashes.push(prior.block_hashes[old_block_index].clone());
            old_cursor = old_base + INPUT_BLOCK_SIZE;
            continue;
        }

        for (offset, item) in block.iter().enumerate().skip(offset_start) {
            let i = block_index * INPUT_BLOCK_SIZE + offset;
            if i > 0 {
                full.update(b",");
            }
            if offset > 0
                && let Some(group) = &mut group
            {
                group.update(b",");
            }
            let cached_item = if i < prefix_len {
                old_cursor = i + 1;
                (i < INPUT_ITEM_SAMPLE).then(|| prior.item_hashes[i].clone())
            } else if i < INPUT_ITEM_SAMPLE {
                find_matching_old_item(
                    item,
                    old_items,
                    prior.item_hashes.len(),
                    &mut old_cursor,
                    i == prefix_len,
                    prefix_len,
                    &mut lookahead_misses,
                )
                .map(|old_i| prior.item_hashes[old_i].clone())
            } else {
                None
            };
            let mut single =
                (i < INPUT_ITEM_SAMPLE && cached_item.is_none()).then(JsonFingerprint::default);
            JsonFingerprint::write_json(item, [Some(&mut full), group.as_mut(), single.as_mut()]);
            if let Some(single) = single {
                item_hashes.push(single.finish());
            } else if let Some(cached) = cached_item {
                item_hashes.push(cached);
            }
        }
        if need_block_hash && block_index == 0 {
            let mut first_block = full.clone();
            first_block.update(b"]");
            block_hashes.push(first_block.finish());
        } else if let Some(mut group) = group {
            group.update(b"]");
            block_hashes.push(group.finish());
        }
    }

    full.update(b"]");
    let fingerprint = full.finish();
    if !sampled_blocks {
        block_hashes.push(fingerprint.clone());
    }
    (fingerprint, item_hashes, block_hashes)
}

fn find_matching_old_block(
    block: &[Value],
    old_items: &[Value],
    old_full_blocks: usize,
    old_cursor: usize,
    prefix_len: usize,
    current_index: usize,
    lookahead_misses: &mut usize,
) -> Option<usize> {
    let first_block = old_cursor.div_ceil(INPUT_BLOCK_SIZE);
    for old_block_index in first_block..old_full_blocks {
        let old_base = old_block_index * INPUT_BLOCK_SIZE;
        if current_index == prefix_len && old_base == prefix_len {
            continue;
        }
        let old_block = &old_items[old_base..old_base + INPUT_BLOCK_SIZE];
        if !block
            .iter()
            .zip(old_block)
            .all(|(a, b)| shallow_same_item(a, b))
        {
            continue;
        }
        if *lookahead_misses >= MAX_LOOKAHEAD_DEEP_MISSES {
            return None;
        }
        if same_items(block, old_block) {
            return Some(old_block_index);
        }
        *lookahead_misses += 1;
    }
    None
}

fn find_matching_old_item(
    item: &Value,
    old_items: &[Value],
    cached_limit: usize,
    old_cursor: &mut usize,
    is_first_diff: bool,
    prefix_len: usize,
    lookahead_misses: &mut usize,
) -> Option<usize> {
    let end = old_items.len().min(cached_limit);
    for (cand, old_item) in old_items.iter().enumerate().take(end).skip(*old_cursor) {
        if is_first_diff && cand == prefix_len {
            continue;
        }
        if !shallow_same_item(item, old_item) {
            continue;
        }
        if *lookahead_misses >= MAX_LOOKAHEAD_DEEP_MISSES {
            return None;
        }
        if same_json(item, old_item) {
            *old_cursor = cand + 1;
            return Some(cand);
        }
        *lookahead_misses += 1;
    }
    None
}

pub(crate) fn request_state(request: &CodexResponsesRequest) -> Value {
    let fingerprint = |value: Option<&str>| value.map(|value| body_fingerprint(value.as_bytes()));
    json!({
        "session": fingerprint(request.client_session_id.as_deref()),
        "clientConversation": fingerprint(request.client_conversation_id.as_deref()),
        "conversation": fingerprint(request.local_conversation_id.as_deref()),
        "window": fingerprint(request.codex_window_id.as_deref()),
        "turnState": fingerprint(request.turn_state.as_deref()),
        "metadataTurnState": request.client_metadata().and_then(|metadata| metadata.get("x-codex-turn-state")).map(json_fingerprint),
        "previousResponse": fingerprint(request.previous_response_id()),
        "promptCacheKey": request.body().get("prompt_cache_key").map(json_fingerprint),
    })
}

pub(crate) fn record_parse_gap(
    trace: &TraceContext,
    reason: &'static str,
    body: Option<&[u8]>,
    event_type: Option<&str>,
) {
    if trace.is_enabled() {
        trace.record_evidence(
            "provider.response.parse_gap",
            json!({
                "reason": reason,
                "body": body.map(body_fingerprint),
                "eventType": event_type.map(|kind| body_fingerprint(kind.as_bytes())),
            }),
        );
    }
}

pub(crate) fn record_response_usage(trace: &TraceContext, event_type: &str, value: &Value) {
    if !trace.is_enabled() {
        return;
    }
    let response = value.get("response").unwrap_or(value);
    let usage = response.get("usage");
    let source = usage.unwrap_or(response);
    let parsed = extract_usage(response);
    trace.record_evidence("provider.response.usage", json!({
        "eventType": event_type,
        "responseId": response.get("id").map(json_fingerprint),
        "boundary": "terminal_event_observed",
        "inputTransformations": input_transformations(value.pointer("/response/input_transformations")),
        "usageState": match usage { None => "missing", Some(Value::Object(_)) => "object", Some(_) => "invalid" },
        "fields": {
            "inputTokens": token_field(source, &["/input_tokens", "/prompt_tokens"]),
            "outputTokens": token_field(source, &["/output_tokens", "/completion_tokens"]),
            "cachedInputTokens": token_field(source, &["/input_tokens_details/cached_tokens", "/prompt_tokens_details/cached_tokens", "/cached_tokens"]),
            "cacheWriteInputTokens": token_field(source, &["/input_tokens_details/cache_write_tokens", "/prompt_tokens_details/cache_write_tokens", "/cache_write_tokens"]),
            "reasoningOutputTokens": token_field(source, &["/output_tokens_details/reasoning_tokens", "/completion_tokens_details/reasoning_tokens", "/reasoning_tokens"]),
            "totalTokens": token_field(source, &["/total_tokens"]),
        },
        "parsedUsage": parsed,
    }));
}

fn input_transformations(value: Option<&Value>) -> Value {
    const KNOWN_REASONS: &[&str] = &[
        "organization_mismatch",
        "end_user_mismatch",
        "model_mismatch",
        "prefix_mismatch",
        "turn_boundary",
    ];
    let items = match value {
        None => return json!({"state": "missing"}),
        Some(Value::Array(items)) => items,
        Some(_) => return json!({"state": "invalid"}),
    };
    let mut by_reason = BTreeMap::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("reasoning")
            || item.get("action").and_then(Value::as_str) != Some("removed")
        {
            continue;
        }
        // 仅允许已知原因作为诊断键，避免保存上游自定义内容
        let reason = item
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| KNOWN_REASONS.contains(reason))
            .unwrap_or("other");
        *by_reason.entry(reason).or_insert(0_usize) += 1;
    }
    json!({
        "state": if items.is_empty() { "empty" } else { "non_empty" },
        "reasoningRemoved": by_reason.values().sum::<usize>(),
        "byReason": by_reason,
    })
}

fn token_field(source: &Value, paths: &[&str]) -> Value {
    // 各已知位置分别记录存在性与数值；取舍仍由共享 usage parser 决定
    Value::Array(
        paths
            .iter()
            .map(|path| match source.pointer(path) {
                Some(value) => match value.as_u64() {
                    Some(value) => json!({"state": "value", "source": path, "value": value}),
                    None => json!({"state": "invalid", "source": path}),
                },
                None => json!({"state": "missing", "source": path}),
            })
            .collect(),
    )
}
