//! Ops 错误查询族

use super::super::*;
use super::usage::push_recovery_join;

const REQUEST_ERROR_SELECT: &str = "select 'model_request'::text as source,
       mr.id as event_id, mr.id as request_id,
       nullif(mr.attempt_count, 0) as attempt_index,
       mr.client_api_key_ref, mr.client_api_key_name_snapshot as client_api_key_name, 'model_request'::text as component, mr.operation,
       mr.protocol, mr.client_transport, mr.requested_model_id, mr.service_tier,
       mr.endpoint, mr.provider_kind, mr.provider_account_ref,
       mr.provider_account_name_snapshot as provider_account_name,
       mr.provider_account_email_snapshot as provider_account_email,
       mr.provider_account_plan_type_snapshot as provider_account_plan_type,
       mr.provider_account_plan_type_display_snapshot as provider_account_plan_type_display,
       mr.provider_account_authentication_kind_snapshot
         as provider_account_authentication_kind,
       mr.upstream_model_id, mr.upstream_transport,
       mr.error_kind as failure_kind,
       mr.upstream_send_state,
       mr.client_status_code, mr.upstream_status_code,
       mr.provider_error_code, mr.client_response_id, mr.upstream_request_id,
       mr.latency_ms,
       coalesce(mr.error_message, mr.error_kind) as message,
       mr.error_details,
       host(mr.client_ip) as client_ip, mr.user_agent,
       mr.reasoning_effort, mr.reasoning_preset, mr.request_kind,
       mr.subagent_kind, mr.compact,
       mr.continuation_affinity_hash, mr.continuation_previous_response_id_hash,
       mr.continuation_unavailable_reason,
       mr.upstream_connection_id, mr.upstream_connection_exit_reason,
       mr.upstream_connection_age_ms, mr.upstream_connection_idle_ms,
       mr.completed_at as occurred_at,
       'model_request:' || mr.id as stable_sort_id, ";

const OPS_EVENT_SELECT: &str = "select 'ops_event'::text as source,
       oe.id as event_id, oe.model_request_id as request_id, oe.attempt_index,
       mr.client_api_key_ref, mr.client_api_key_name_snapshot as client_api_key_name, oe.component, oe.operation,
       mr.protocol, mr.client_transport, mr.requested_model_id, mr.service_tier,
       mr.endpoint, oe.provider_kind, oe.provider_account_ref,
       oe.provider_account_name_snapshot as provider_account_name,
       oe.provider_account_email_snapshot as provider_account_email,
       oe.provider_account_plan_type_snapshot as provider_account_plan_type,
       oe.provider_account_plan_type_display_snapshot as provider_account_plan_type_display,
       oe.provider_account_authentication_kind_snapshot
         as provider_account_authentication_kind,
       oe.upstream_model_id, null::text as upstream_transport, oe.failure_kind,
       oe.upstream_send_state,
       null::integer as client_status_code, oe.status_code as upstream_status_code,
       oe.provider_error_code, mr.client_response_id, oe.upstream_request_id,
       oe.latency_ms, oe.message, oe.error_details,
       host(mr.client_ip) as client_ip, mr.user_agent,
       mr.reasoning_effort, mr.reasoning_preset, mr.request_kind,
       mr.subagent_kind, mr.compact,
       mr.continuation_affinity_hash, mr.continuation_previous_response_id_hash,
       null::text as continuation_unavailable_reason,
       null::text as upstream_connection_id,
       null::text as upstream_connection_exit_reason,
       null::bigint as upstream_connection_age_ms,
       null::bigint as upstream_connection_idle_ms,
       oe.created_at as occurred_at,
       'ops_event:' || oe.id as stable_sort_id, ";

const RECOVERY_SELECT: &str = "recovery.id as recovery_request_id,
     case when recovery.id is not null then mr.recovered_at end as recovered_at,
     case when mr.recovery_request_id is not null and recovery.id is null then 0
          else coalesce(mr.recovery_attempt_count, 0) end as recovery_attempt_count,
     case when mr.recovery_request_id is null or recovery.id is not null
          then mr.recovery_retry_delay_ms end as recovery_retry_delay_ms,
     case when mr.recovery_request_id is null or recovery.id is not null
          then mr.recovery_total_latency_ms end as recovery_total_latency_ms ";

fn push_request_error_select(query: &mut QueryBuilder<Postgres>, scope: &ProviderScope) {
    query
        .push(REQUEST_ERROR_SELECT)
        .push(RECOVERY_SELECT)
        .push("from model_request_observations mr");
    push_recovery_join(query, scope);
    query.push(" where true");
}

fn push_event_select(query: &mut QueryBuilder<Postgres>, scope: &ProviderScope) {
    query.push(OPS_EVENT_SELECT).push(RECOVERY_SELECT).push(
        "from ops_events oe left join model_request_observations mr on mr.id = oe.model_request_id",
    );
    push_recovery_join(query, scope);
    query.push(" where true");
}

// 有请求的事件要同时核对请求与事件归属，独立系统故障只认宿主实际写入的组件
fn push_builtin_event_filter(query: &mut QueryBuilder<Postgres>) {
    let request = host_request_predicate(&ProviderScope::Builtin, "mr");
    let event = builtin_provider_predicate("oe.provider_kind", None);
    query.push(format!(
        " and ((oe.model_request_id is not null and ({request})
                 and (oe.provider_kind is null or ({event})))
            or (oe.model_request_id is null and (({event}) or (
                  oe.component in ('admin','health','worker','system_update','core','store')
                  and (oe.provider_kind, oe.provider_account_ref, oe.provider_account_name_snapshot,
                       oe.provider_account_email_snapshot, oe.provider_account_authentication_kind_snapshot,
                       oe.provider_account_plan_type_snapshot, oe.provider_account_plan_type_display_snapshot,
                       oe.upstream_model_id, oe.upstream_request_id, oe.provider_error_code,
                       oe.upstream_send_state, oe.status_code, oe.retry_after_ms) is null
            ))))"
    ));
}

pub(crate) async fn list_ops_errors(
    connection: &mut ObservabilityConnection,
    query: OpsErrorQuery,
) -> StoreResult<OpsErrorPage> {
    validate_ops_error_filter(&query.filter)?;
    let mut transaction = analytics::begin_snapshot(connection).await?;
    let offset = observability_page_offset(query.current_page, query.page_size)?;
    let (total, page) = if query.current_page == 1 {
        let total = count_ops_errors(&mut transaction, query.range, &query.filter).await?;
        (
            total,
            (total > 0).then_some(TimePage {
                range: query.range,
                offset,
                total: Some(total),
            }),
        )
    } else {
        ops_time_page(&mut transaction, &query, offset).await?
    };
    let items = match page {
        Some(page) => list_ops_error_items_at(&mut transaction, &query, page).await?,
        None => Vec::new(),
    };
    transaction
        .commit()
        .await
        .map_err(|error| postgres_unavailable("complete Ops page snapshot", error))?;
    Ok(OpsErrorPage {
        items,
        current_page: query.current_page,
        page_size: query.page_size.get(),
        total,
    })
}

/// 精确故障导出复用错误投影，不经过列表时间窗口或聚合缓存
pub(crate) async fn diagnostic_errors(
    connection: &mut PgConnection,
    target: &gateway_admin::model::diagnostics::DiagnosticTarget,
    scope: &ProviderScope,
    limit: u16,
) -> StoreResult<Vec<OpsErrorRecord>> {
    use gateway_admin::model::diagnostics::DiagnosticTarget;
    require_nonempty("diagnostic target", "id", target.id())?;
    validate_text(target.id(), MAX_FILTER_BYTES, "diagnostic target ID")?;
    let mut statement = QueryBuilder::<Postgres>::new("select * from (");
    match target {
        DiagnosticTarget::Request(id) => {
            push_request_error_select(&mut statement, scope);
            statement.push(" and mr.id = ").push_bind(id);
            push_provider_scope(&mut statement, Some(scope))?;
            statement.push(" and mr.error_kind is not null union all ");
            push_event_select(&mut statement, scope);
            statement.push(" and oe.model_request_id = ").push_bind(id);
        }
        DiagnosticTarget::Operation(id) => {
            push_event_select(&mut statement, scope);
            statement.push(" and oe.id = ").push_bind(id);
        }
    }
    if *scope == ProviderScope::Builtin {
        push_builtin_event_filter(&mut statement);
    } else {
        push_provider_scope(&mut statement, Some(scope))?;
    }
    statement
        .push(") errors order by (source = 'model_request') desc, occurred_at desc, stable_sort_id desc limit ")
        .push_bind(i64::from(limit));
    let rows = statement
        .build()
        .fetch_all(connection)
        .await
        .map_err(|source| postgres_unavailable("export diagnostic errors", source))?;
    rows.iter().map(ops_error_from_row).collect()
}

async fn list_ops_error_items_at(
    connection: &mut PgConnection,
    query: &OpsErrorQuery,
    page: TimePage,
) -> StoreResult<Vec<OpsErrorRecord>> {
    let total =
        i64::try_from(page.total.unwrap_or(0)).map_err(|_| invalid("Ops count overflows i64"))?;
    let limit = i64::from(query.page_size.get()).min(total - page.offset);
    let reverse_offset = total - page.offset - limit;
    let ascending = reverse_offset < page.offset;
    let offset = if ascending {
        reverse_offset
    } else {
        page.offset
    };
    let branch_limit = offset + limit;
    let order = if ascending { " asc" } else { " desc" };
    let mut statement =
        QueryBuilder::<Postgres>::new("with candidate_page as materialized (select * from ((");
    statement.push("select 'model_request'::text as source, mr.id as event_id, mr.completed_at as occurred_at, 'model_request:' || mr.id as stable_sort_id from model_request_observations mr where true");
    push_request_error_predicates(&mut statement, page.range, &query.filter);
    statement
        .push(" order by mr.completed_at")
        .push(order)
        .push(", mr.id")
        .push(order);
    statement.push(" limit ").push_bind(branch_limit);
    statement.push(") union all (");
    statement.push("select 'ops_event'::text as source, oe.id as event_id, oe.created_at as occurred_at, 'ops_event:' || oe.id as stable_sort_id from ops_events oe left join model_request_observations mr on mr.id=oe.model_request_id where true");
    push_ops_event_predicates(&mut statement, page.range, &query.filter);
    statement
        .push(" order by oe.created_at")
        .push(order)
        .push(", oe.id")
        .push(order);
    statement.push(" limit ").push_bind(branch_limit);
    statement
        .push(")) e order by occurred_at")
        .push(order)
        .push(", stable_sort_id")
        .push(order);
    statement
        .push(" limit ")
        .push_bind(limit)
        .push(" offset ")
        .push_bind(offset);
    statement.push(") select details.* from candidate_page page cross join lateral (");
    push_request_error_select(&mut statement, &ProviderScope::Builtin);
    statement.push(" and page.source='model_request' and mr.id=page.event_id union all ");
    push_event_select(&mut statement, &ProviderScope::Builtin);
    statement.push(" and page.source='ops_event' and oe.id=page.event_id) details order by page.occurred_at desc,page.stable_sort_id desc");
    let rows = statement
        .build()
        .fetch_all(connection)
        .await
        .map_err(|source| postgres_unavailable("list ops errors", source))?;
    rows.iter().map(ops_error_from_row).collect()
}

async fn ops_time_page(
    connection: &mut PgConnection,
    query: &OpsErrorQuery,
    offset: i64,
) -> StoreResult<(u64, Option<TimePage>)> {
    // 两个来源先各自精确分段，合并分钟计数后再定位同一个全局页码
    let mut statement = QueryBuilder::<Postgres>::new(
        "select bucket_start, sum(request_count)::bigint as request_count from (
         select date_bin(interval '1 minute', mr.completed_at, timestamptz 'epoch') as bucket_start,
                count(*)::bigint as request_count
         from model_request_observations mr where true",
    );
    push_request_error_predicates(&mut statement, query.range, &query.filter);
    statement.push(" group by bucket_start union all ");
    statement.push(
        "select date_bin(interval '1 minute', oe.created_at, timestamptz 'epoch') as bucket_start,
                count(*)::bigint as request_count
         from ops_events oe left join model_request_observations mr on mr.id=oe.model_request_id where true",
    );
    push_ops_event_predicates(&mut statement, query.range, &query.filter);
    statement
        .push(" group by bucket_start) counts group by bucket_start order by bucket_start desc");
    let rows = statement
        .build()
        .fetch_all(connection)
        .await
        .map_err(|source| postgres_unavailable("locate Ops page", source))?;
    time_page_from_counts(&rows, query.range, offset, query.page_size)
}

pub(crate) async fn count_ops_errors(
    connection: &mut sqlx::PgConnection,
    range: ObservabilityRange,
    filter: &OpsErrorFilter,
) -> StoreResult<u64> {
    let mut statement = QueryBuilder::<Postgres>::new(
        "select coalesce(sum(source_count), 0)::bigint from (select count(*)::bigint as source_count from model_request_observations mr where true",
    );
    push_request_error_predicates(&mut statement, range, filter);
    statement.push(
        " union all select count(*)::bigint as source_count from ops_events oe left join model_request_observations mr on mr.id = oe.model_request_id where true",
    );
    push_ops_event_predicates(&mut statement, range, filter);
    statement.push(") counts");
    let total = statement
        .build_query_scalar::<i64>()
        .fetch_one(connection)
        .await
        .map_err(|source| postgres_unavailable("count ops errors", source))?;
    to_u64(total)
}

fn push_request_error_predicates(
    statement: &mut QueryBuilder<Postgres>,
    range: ObservabilityRange,
    filter: &OpsErrorFilter,
) {
    // 错误事实独立于请求结束状态；主动取消不属于需要排查的错误
    // 列表和总数共用此条件，避免流式响应中的错误因 outcome 被漏掉
    statement.push(" and mr.error_kind is not null and mr.error_kind <> 'cancelled'");
    statement
        .push(" and ")
        .push(host_request_predicate(&ProviderScope::Builtin, "mr"));
    push_range(statement, "mr.completed_at", range);
    for (column, value) in [
        ("mr.client_api_key_ref", &filter.client_api_key_ref),
        ("mr.id", &filter.request_id),
        ("mr.provider_account_ref", &filter.provider_account_ref),
        ("mr.provider_kind", &filter.provider_kind),
        ("mr.operation", &filter.operation),
        ("mr.upstream_transport", &filter.transport),
        ("mr.upstream_request_id", &filter.upstream_request_id),
    ] {
        push_text_equality(statement, column, value);
    }
    push_response_id_filter(statement, "mr.client_response_id", filter);
    push_text_equality(statement, "mr.upstream_model_id", &filter.model);
    if let Some(index) = filter.attempt_index {
        statement.push(" and nullif(mr.attempt_count, 0) = ");
        statement.push_bind(i32::try_from(index).unwrap_or(i32::MAX));
    }
    if let Some(status) = filter.status_code {
        statement
            .push(" and (mr.client_status_code = ")
            .push_bind(i32::from(status))
            .push(" or mr.upstream_status_code = ")
            .push_bind(i32::from(status))
            .push(")");
    }
    if let Some(status) = filter.client_status_code {
        statement
            .push(" and mr.client_status_code = ")
            .push_bind(i32::from(status));
    }
    if let Some(status) = filter.upstream_status_code {
        statement.push(" and mr.upstream_status_code = ");
        statement.push_bind(i32::from(status));
    }
    if let Some(search) = &filter.search {
        push_contains_search(
            statement,
            &[
                "mr.id",
                "mr.client_api_key_ref",
                "mr.provider_account_ref",
                "mr.upstream_request_id",
                "mr.provider_error_code",
            ],
            search,
        );
    }
}

fn push_ops_event_predicates(
    statement: &mut QueryBuilder<Postgres>,
    range: ObservabilityRange,
    filter: &OpsErrorFilter,
) {
    push_range(statement, "oe.created_at", range);
    push_builtin_event_filter(statement);
    for (column, value) in [
        ("mr.client_api_key_ref", &filter.client_api_key_ref),
        ("oe.model_request_id", &filter.request_id),
        ("oe.provider_account_ref", &filter.provider_account_ref),
        ("oe.provider_kind", &filter.provider_kind),
        ("oe.operation", &filter.operation),
        ("oe.upstream_request_id", &filter.upstream_request_id),
    ] {
        push_text_equality(statement, column, value);
    }
    // 运维事件没有上游传输类型和客户端状态码，不能借用关联请求的事实
    if filter.transport.is_some() || filter.client_status_code.is_some() {
        statement.push(" and false");
    }
    push_response_id_filter(statement, "mr.client_response_id", filter);
    push_text_equality(statement, "oe.upstream_model_id", &filter.model);
    if let Some(index) = filter.attempt_index {
        statement.push(" and oe.attempt_index = ");
        statement.push_bind(i32::try_from(index).unwrap_or(i32::MAX));
    }
    for status in [filter.status_code, filter.upstream_status_code]
        .into_iter()
        .flatten()
    {
        statement.push(" and oe.status_code = ");
        statement.push_bind(i32::from(status));
    }
    if let Some(search) = &filter.search {
        push_contains_search(
            statement,
            &[
                "oe.id",
                "oe.model_request_id",
                "mr.client_api_key_ref",
                "oe.provider_account_ref",
                "oe.upstream_request_id",
                "oe.provider_error_code",
            ],
            search,
        );
    }
}

fn push_range(statement: &mut QueryBuilder<Postgres>, column: &str, range: ObservabilityRange) {
    statement.push(format!(" and {column} >= "));
    statement.push_bind(range.start);
    statement.push(format!(" and {column} < "));
    statement.push_bind(range.end);
}

fn push_text_equality(
    statement: &mut QueryBuilder<Postgres>,
    column: &str,
    value: &Option<String>,
) {
    if let Some(value) = value {
        statement.push(format!(" and {column} = "));
        statement.push_bind(value.clone());
    }
}

fn push_response_id_filter(
    statement: &mut QueryBuilder<Postgres>,
    column: &str,
    filter: &OpsErrorFilter,
) {
    if let Some(value) = &filter.response_id {
        statement.push(format!(" and {column} = "));
        statement.push_bind(value.as_bytes().to_vec());
    }
}

fn push_contains_search(statement: &mut QueryBuilder<Postgres>, columns: &[&str], value: &str) {
    let pattern = literal_contains_pattern(value);
    statement.push(" and (");
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            statement.push(" or ");
        }
        statement.push(format!("{column} like "));
        statement.push_bind(pattern.clone());
        statement.push(" escape '\\'");
    }
    statement
        .push(" or mr.client_api_key_name_snapshot ilike ")
        .push_bind(pattern)
        .push(" escape '\\'");
    statement.push(")");
}
