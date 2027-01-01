//! 请求、尝试与外部贡献的平台归属及完成用量条件

use crate::StoreResult;
use std::sync::LazyLock;

use gateway_admin::{
    model::usage_data::{ProviderScope, UsageReadFilter, UsageRecordFilter},
    ports::provider::BuiltinProviders,
};
use sqlx::{Postgres, QueryBuilder};

/// 只把已完整交付给客户端、且存在用量证据的成功响应投影为用量事实
///
/// `model_requests` 同时承担执行审计：包括上游已发送、但尚未收到首个事件就断开的
/// WebSocket 请求
/// 这些失败仍必须留给 Ops Errors 和调度健康度分析，不能混入用量、
/// 成本、账号使用次数或请求明细
/// Provider 原生端点也会写入执行审计；standalone search 没有模型、Token 或费用事实，
/// 因此不属于用量记录
/// 图片端点由请求意图证明其用量语义，不依赖文本模型字段
/// WebSocket 的每个 `response.create` 没有独立 HTTP 状态码，不能沿用连接握手的 101
/// 插件自定义端点按整条连接执行，101 是该次执行的交付状态，仍须成功终结并有用量证据
/// OpenAI Provider 将 `generate=false` 归类为 `prewarm`：它只准备连接与上下文，
/// 本地预热没有上游 attempt，两种预热都只保留原始审计和实际费用事实
pub(crate) fn completed_usage_fact_predicate(alias: &str) -> String {
    completed_usage_in_scope(alias, &ProviderScope::All)
}

pub(super) fn completed_builtin_usage_predicate(alias: &str) -> String {
    completed_usage_in_scope(alias, &ProviderScope::Builtin)
}

fn completed_usage_in_scope(alias: &str, scope: &ProviderScope) -> String {
    // 内置平台保持 delivered 部分索引的条件，避免分页和账号查询扫描未交付的请求
    let plugin_handshake = if *scope == ProviderScope::Builtin {
        String::new()
    } else {
        format!(
            " or ({alias}.client_transport = 'websocket' and {alias}.client_status_code = 101
                   and {alias}.provider_origin = 'plugin' and {alias}.operation = 'provider_http')"
        )
    };
    let evidence = usage_evidence_predicate(alias);
    format!(
        "{alias}.outcome = 'succeeded'
         and {alias}.downstream_committed_at is not null
         and ({alias}.provider_kind is distinct from 'openai'
              or {alias}.request_kind is distinct from 'prewarm')
         and ({alias}.attempt_count > 0 or {alias}.request_kind is distinct from 'prewarm')
         and (({alias}.client_transport = 'websocket' and {alias}.client_status_code is null)
              or {alias}.client_status_code between 200 and 399{plugin_handshake})
         and ({evidence})"
    )
}

fn usage_evidence_predicate(alias: &str) -> String {
    format!(
        "{alias}.requested_model_id is not null
         or {alias}.upstream_model_id is not null
         or {alias}.image_generation_requested
         or {alias}.input_tokens is not null
         or {alias}.output_tokens is not null
         or {alias}.cached_input_tokens is not null
         or {alias}.cache_write_input_tokens is not null
         or {alias}.reasoning_output_tokens is not null
         or {alias}.image_input_tokens is not null
         or {alias}.image_output_tokens is not null
         or {alias}.total_tokens is not null
         or {alias}.cost_amount is not null"
    )
}

pub(crate) fn push_completed_usage_fact_filter(query: &mut QueryBuilder<Postgres>) {
    query
        .push(" and ")
        .push(completed_builtin_usage_predicate("mr"));
}

/// 排除已由后续成功请求恢复的会话续接中间失败
///
/// 原始请求审计仍保留该行；默认业务指标只把最终成功链视为一次结果
pub(crate) fn push_unrecovered_request_filter(query: &mut QueryBuilder<Postgres>, alias: &str) {
    query.push(format!(" and {alias}.recovered_at is null"));
}

// 列名和别名只取自查询代码，调用方的筛选值一律绑定
pub(super) fn builtin_provider_predicate(provider: &str) -> String {
    // 只展开编译期注册名，保持原有 IN 谓词及查询计划，不在请求路径读取动态目录
    static KINDS: LazyLock<String> = LazyLock::new(|| BuiltinProviders::KINDS.join("','"));
    format!("{provider} in ('{}')", KINDS.as_str())
}

// 无执行身份的历史请求按平台 ID 判断，冻结的插件来源不能凭同名平台进入
pub(super) fn builtin_request_predicate(alias: &str) -> String {
    let platform = builtin_provider_predicate(&format!("{alias}.provider_kind"));
    format!(
        "({platform} and ({alias}.provider_origin is null or {alias}.provider_origin='builtin'))"
    )
}

/// 只在读取源记录或建立新投影时分类。撤销旧投影必须沿用入桶时的分类。
pub(super) fn usage_cost_source(alias: &str) -> String {
    let builtin = builtin_request_predicate(alias);
    format!(
        "case when {alias}.operation='count_tokens' and {alias}.cost_source='unavailable'
              and {alias}.outcome='succeeded' and {builtin} then 'not_billable'
         else {alias}.cost_source end"
    )
}

pub(super) fn push_builtin_request_filter(query: &mut QueryBuilder<Postgres>, alias: &str) {
    query.push(" and ").push(builtin_request_predicate(alias));
}

// 仅用于已核对主请求归属的关联事件，旧事件可能没有单独记录尝试平台
pub(super) fn builtin_attempt_predicate(alias: &str) -> String {
    let column = format!("{alias}.provider_kind");
    let platform = builtin_provider_predicate(&column);
    format!("({column} is null or {platform})")
}

pub(super) fn push_builtin_contribution_filter(query: &mut QueryBuilder<Postgres>) {
    query
        .push(" and ")
        .push(builtin_provider_predicate("dimensions[1]"));
}

// 通用用量服务在入口按主体填入默认范围，直接调用该端口时沿用全平台语义
pub(super) fn usage_data_scope(scope: Option<&ProviderScope>) -> &ProviderScope {
    scope.unwrap_or(&ProviderScope::All)
}

pub(super) fn push_provider_scope(
    query: &mut QueryBuilder<Postgres>,
    scope: &ProviderScope,
) -> StoreResult<()> {
    match scope {
        ProviderScope::Builtin => push_builtin_request_filter(query, "mr"),
        ProviderScope::PluginInstance(id) => {
            let instance = uuid::Uuid::parse_str(id)
                .map_err(|_| super::usage_data::invalid("invalid provider instance"))?;
            query
                .push(" and mr.provider_origin='plugin' and mr.provider_instance_id=")
                .push_bind(instance);
        }
        ProviderScope::Provider(provider) => {
            query
                .push(" and mr.provider_kind=")
                .push_bind(provider.clone());
        }
        ProviderScope::All => {}
    }
    Ok(())
}

pub(super) fn push_record_filter(
    query: &mut QueryBuilder<Postgres>,
    filter: &UsageRecordFilter,
    model_column: &str,
) -> StoreResult<()> {
    push_provider_scope(query, usage_data_scope(filter.scope.as_ref()))?;
    for (column, value) in [
        ("mr.provider_kind", &filter.provider),
        ("mr.provider_operation", &filter.provider_operation),
        (model_column, &filter.model),
        ("mr.provider_account_ref", &filter.account_ref),
        ("mr.client_api_key_ref", &filter.client_key_ref),
    ] {
        if let Some(value) = value {
            query
                .push(format!(" and {column}="))
                .push_bind(value.clone());
        }
    }
    Ok(())
}

pub(super) fn push_usage_read_filter(
    query: &mut QueryBuilder<Postgres>,
    filter: &UsageReadFilter,
) -> StoreResult<()> {
    push_record_filter(query, &filter.records, "mr.upstream_model_id")?;
    if let Some(group) = &filter.routing_group_ref {
        query
            .push(" and mr.routing_group_refs @> array[")
            .push_bind(group.clone())
            .push("]::text[]");
    }
    Ok(())
}

pub(super) fn push_contribution_filter(
    query: &mut QueryBuilder<Postgres>,
    filter: &UsageRecordFilter,
) {
    // 贡献中的 operation 是网关操作，不能推断插件操作或所属实例
    if filter.provider_operation.is_some() {
        query.push(" and false");
        return;
    }
    match usage_data_scope(filter.scope.as_ref()) {
        ProviderScope::Builtin => push_builtin_contribution_filter(query),
        ProviderScope::PluginInstance(_) => {
            query.push(" and false");
            return;
        }
        ProviderScope::Provider(provider) => {
            query
                .push(" and a.dimensions[1]=")
                .push_bind(provider.clone());
        }
        ProviderScope::All => {}
    }
    for (index, value) in [
        (1, &filter.provider),
        (2, &filter.model),
        (3, &filter.account_ref),
        (4, &filter.client_key_ref),
    ] {
        if let Some(value) = value {
            query
                .push(format!(" and a.dimensions[{index}]="))
                .push_bind(value.clone());
        }
    }
}
