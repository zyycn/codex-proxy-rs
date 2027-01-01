//! 按恢复关系和客户端响应标识查找续写链，列表查询不加载诊断

use super::super::*;
use admin_observability::{ReplayAttempt, ReplayEvidence, ReplaySample};
use gateway_core::diagnostics::response_id_hash;
use gateway_core::routing::ProviderKind;
use serde_json::Value;

#[derive(sqlx::FromRow)]
struct Recovery {
    id: String,
    reason: Option<String>,
    affinity: String,
    started_at: DateTime<Utc>,
    previous_hash: Option<String>,
    turn_hash: Option<String>,
    completed_at: DateTime<Utc>,
    attempts: i32,
    recovery_id: Option<String>,
    recovered_at: Option<DateTime<Utc>>,
    response_id: Option<Vec<u8>>,
}

pub(super) async fn replay_evidence(
    connection: &mut PgConnection,
    request: &admin_observability::UsageRecord,
    related: &[Value],
    scope: &ProviderScope,
) -> StoreResult<Option<ReplayEvidence>> {
    if request.error_kind.as_deref() != Some("continuation_recovery_required")
        && !related.iter().any(|item| item["relation"] == "recovers")
    {
        return Ok(None);
    }
    let client = &request.client_api_key_ref;
    // 关联候选也在截取前按入口范围过滤，避免其他平台占用同 Key 的样本名额
    let failure_scope = host_request_predicate(scope, "f");
    let recovery_scope = host_request_predicate(scope, "r");
    let links = sqlx::query_as::<_, Recovery>(sqlx::AssertSqlSafe(format!(
        "select f.id, f.continuation_unavailable_reason as reason, f.started_at,
                f.continuation_affinity_hash as affinity,
                f.continuation_previous_response_id_hash as previous_hash,
                f.diagnostic_trace_json ->> 'turnHash' as turn_hash,
                f.completed_at, f.recovery_attempt_count as attempts,
                r.id as recovery_id, r.completed_at as recovered_at, r.client_response_id as response_id
           from model_request_observations f
           left join model_requests r on r.id = f.recovery_request_id
             and {recovery_scope} and r.client_api_key_ref = f.client_api_key_ref
             and r.continuation_affinity_hash = f.continuation_affinity_hash
          where {failure_scope} and (f.id = $1 or f.recovery_request_id = $1) and f.client_api_key_ref = $2
            and f.error_kind = 'continuation_recovery_required'
            and f.client_transport = 'websocket' and f.continuation_affinity_hash is not null
            and (r.id is not null or (f.recovery_request_id is null and f.recovery_attempt_count > 0))
          limit 2"
    )))
    .bind(&request.id)
    .bind(client)
    .fetch_all(&mut *connection)
    .await
    .map_err(|source| postgres_unavailable("load continuation recovery", source))?;
    let [link] = links.as_slice() else {
        return Ok(None);
    };

    let candidate_scope = host_request_predicate(scope, "mr");
    let first_id = first_replay(connection, client, link, &candidate_scope).await?;
    let (before, next) = if first_id.is_some() {
        (
            parent_request(connection, client, link, &candidate_scope).await?,
            next_request(connection, client, link, &candidate_scope).await?,
        )
    } else {
        (None, None)
    };
    let ids = [
        Some(&link.id),
        first_id.as_ref(),
        link.recovery_id.as_ref(),
        before.as_ref(),
        next.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(String::as_str)
    .collect::<Vec<_>>();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select id, outcome, provider_account_ref, input_tokens, cached_input_tokens,
                attempt_count, provider_kind,
                case when (id = $4 or id = $5) and upstream_send_state = 'sent'
                     then diagnostic_trace_json end as trace
           from model_requests mr where {candidate_scope} and id = any($1) and client_api_key_ref = $2
             and continuation_affinity_hash = $3"
    )))
    .bind(ids)
    .bind(client)
    .bind(&link.affinity)
    .bind(&before)
    .bind(&first_id)
    .fetch_all(connection)
    .await
    .map_err(|source| postgres_unavailable("load continuation samples", source))?;
    let mut samples = HashMap::new();
    for row in rows {
        let id: String = get(&row, "id")?;
        let attempt = to_u32(get(&row, "attempt_count")?)?;
        let provider: Option<String> = get(&row, "provider_kind")?;
        let trace: Option<Value> = get(&row, "trace")?;
        samples.insert(
            id.clone(),
            ReplaySample {
                id,
                outcome: get(&row, "outcome")?,
                account: get(&row, "provider_account_ref")?,
                input_tokens: optional_unsigned(&row, "input_tokens")?,
                cached_input_tokens: optional_unsigned(&row, "cached_input_tokens")?,
                sent_attempt: provider
                    .and_then(|kind| ProviderKind::new(kind).ok())
                    .zip(trace)
                    .map(|(kind, trace)| ReplayAttempt::new(kind, attempt, trace)),
            },
        );
    }
    let Some(failure) = samples.remove(&link.id) else {
        return Ok(None);
    };
    // 首次重放即成功时，只为首条样本保留出站证据
    let first = first_id.and_then(|id| {
        let sample = samples.get_mut(&id)?;
        let sent_attempt = sample.sent_attempt.take();
        Some(ReplaySample {
            sent_attempt,
            ..sample.clone()
        })
    });
    Ok(Some(ReplayEvidence {
        failure,
        comparison: Default::default(),
        reason: link.reason.clone(),
        recovery: link.recovery_id.as_ref().and_then(|id| samples.remove(id)),
        first,
        before: before.and_then(|id| samples.remove(&id)),
        next: next.and_then(|id| samples.remove(&id)),
    }))
}

async fn first_replay(
    connection: &mut PgConnection,
    client: &str,
    link: &Recovery,
    candidate_scope: &str,
) -> StoreResult<Option<String>> {
    let Some(turn) = &link.turn_hash else {
        return Ok(None);
    };
    // 按发起时间取首次重放，候选数或成功请求与终态记录不符时不做推断
    let replays =
        sqlx::query_as::<_, (String, DateTime<Utc>, String)>(sqlx::AssertSqlSafe(format!(
            "select id, started_at, outcome from (
            select id, started_at, outcome, continuation_requested, continuation_affinity_hash,
                   request_kind, diagnostic_trace_json
            from model_requests mr where {candidate_scope} and client_api_key_ref = $1
              and started_at between $2 and $2 + make_interval(secs => $3)
            order by started_at, id limit 256
         ) r where continuation_affinity_hash = $4 and not continuation_requested
            and request_kind is distinct from 'prewarm'
            and diagnostic_trace_json ->> 'turnHash' = $5
            and ($6::timestamptz is null or started_at <= $6)
         order by started_at, id"
        )))
        .bind(client)
        .bind(link.completed_at)
        .bind(gateway_core::engine::observation::REQUEST_RECOVERY_WINDOW.as_secs_f64())
        .bind(&link.affinity)
        .bind(turn)
        .bind(link.recovered_at)
        .fetch_all(connection)
        .await
        .map_err(|source| postgres_unavailable("load continuation replays", source))?;
    if let Some((id, started, _)) = replays.first()
        && Some(replays.len()) == usize::try_from(link.attempts).ok()
        && replays.get(1).is_none_or(|second| second.1 > *started)
        && link
            .recovery_id
            .as_ref()
            .is_none_or(|success| replays.last().is_some_and(|r| &r.0 == success))
        && replays.iter().all(|(id, _, outcome)| {
            (outcome == "succeeded") == (Some(id) == link.recovery_id.as_ref())
        })
    {
        return Ok(Some(id.clone()));
    }

    Ok(None)
}

async fn parent_request(
    connection: &mut PgConnection,
    client: &str,
    link: &Recovery,
    candidate_scope: &str,
) -> StoreResult<Option<String>> {
    let Some(previous) = &link.previous_hash else {
        return Ok(None);
    };
    // 先按现有客户端时间索引截取候选，不能把相邻时间或同一会话当作父子关系
    let parents = sqlx::query_as::<_, (String, Vec<u8>)>(
        sqlx::AssertSqlSafe(format!("select id, client_response_id from (
            select id, client_response_id, continuation_affinity_hash, request_kind, outcome, completed_at
            from model_requests mr where {candidate_scope} and client_api_key_ref = $1 and started_at < $2
            order by started_at desc, id desc limit 256
         ) p where continuation_affinity_hash = $3 and outcome = 'succeeded'
            and completed_at <= $2 and client_response_id is not null
            and request_kind is distinct from 'prewarm'")),
    )
    .bind(client)
    .bind(link.started_at)
    .bind(&link.affinity)
    .fetch_all(connection)
    .await
    .map_err(|source| postgres_unavailable("load continuation parents", source))?;

    let mut matches = parents
        .into_iter()
        .filter(|(_, response)| response_id_hash(response, client) == *previous);
    let first = matches.next();
    Ok(first.filter(|_| matches.next().is_none()).map(|(id, _)| id))
}

async fn next_request(
    connection: &mut PgConnection,
    client: &str,
    link: &Recovery,
    candidate_scope: &str,
) -> StoreResult<Option<String>> {
    let (Some(response), Some(completed)) = (&link.response_id, link.recovered_at) else {
        return Ok(None);
    };
    let mut children = sqlx::query_scalar::<_, String>(
        sqlx::AssertSqlSafe(format!("select id from (
            select id, request_kind, continuation_affinity_hash, request_observation_json
            from model_requests mr where {candidate_scope} and client_api_key_ref = $1 and started_at >= $2
            order by started_at, id limit 256
         ) c where continuation_affinity_hash = $3
            and request_kind is distinct from 'prewarm'
            and request_observation_json #>> '{{continuation,previousResponseIdHash}}' = $4
         limit 2")),
    )
    .bind(client)
    .bind(completed)
    .bind(&link.affinity)
    .bind(response_id_hash(response, client))
    .fetch_all(connection)
    .await
    .map_err(|source| postgres_unavailable("load continuation children", source))?;

    Ok(if children.len() == 1 {
        children.pop()
    } else {
        None
    })
}
