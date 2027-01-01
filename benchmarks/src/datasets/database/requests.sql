-- 每对请求使用相同 Key 和模型，时间均匀覆盖 24 小时，混合数据中奇数行由插件处理
insert into model_requests(
    id, client_api_key_ref, operation, client_transport, requested_model_id,
    provider_kind, provider_origin, provider_instance_id, provider_account_ref,
    upstream_model_id, upstream_transport, attempt_count, upstream_send_state,
    downstream_committed_at, outcome, client_status_code, upstream_status_code,
    input_tokens, output_tokens, total_tokens, cost_source, cost_amount, cost_currency,
    started_at, recovery_lease_expires_at, completed_at, request_observation_json
)
select 'req_' || lpad(i::text, 12, '0'), 'bench-key-' || ((i / 2) % 4),
       'responses', 'http_sse', model,
       case when plugin then 'p-bench' else 'openai' end,
       case when plugin then 'plugin' else 'builtin' end,
       case when plugin then '11111111-1111-4111-8111-111111111111'::uuid end,
       case when plugin then 'plugin_' || ((i / 2) % 100) else 'acct_' || ((i / 2) % 10) end,
       model, 'http_sse', 1, 'sent', started + interval '10 milliseconds',
       'succeeded', 200, 200, 8, 2, 10, 'provider_reported', 0.01, 'USD',
       started, started + interval '5 minutes', started + interval '50 milliseconds',
       '{"request":{"configRevision":1,"protocol":"openai","endpoint":"/v1/responses","compact":false},
         "routing":{"scope":"all","groupRefs":[],"groupNamesSnapshot":[]},
         "timings":{"local":{"latencyMs":50}}}'::jsonb
from (
    select i, $3::boolean and i % 2 = 1 as plugin,
           'model-' || ((i / 2) % 17) as model,
           $4::timestamptz + interval '24 hours' * ((i % $5::bigint)::double precision / $5) as started
    from generate_series($1::bigint, $2::bigint) i
) data;
