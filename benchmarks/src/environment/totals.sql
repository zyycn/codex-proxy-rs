-- compare 的两个独立库可能来自不同提交。按库确定测量列，每轮只统计一种存储格式。
do $$
begin
    if exists (select from pg_attribute where attrelid='model_requests'::regclass
               and attname='diagnostic_trace_zstd' and not attisdropped) then
        create temporary view measured_requests as
            select *, octet_length(diagnostic_trace_zstd) as trace_bytes,
                   pg_column_size(diagnostic_trace_zstd) as trace_storage from model_requests;
    else
        create temporary view measured_requests as
            select *, octet_length(diagnostic_trace_json::text) as trace_bytes,
                   pg_column_size(diagnostic_trace_json) as trace_storage from model_requests;
    end if;
end $$;

-- 独立测试库中只有本轮请求。按请求 ID 对账，避免总额抵消单笔差异。
select json_build_object(
    'requests', count(*), 'running', count(*) filter(where outcome='running'),
    'trace_bytes', round(avg(trace_bytes)),
    -- 均值按全部请求摊销，整表含 TOAST 和索引。排空后采样，不计入请求耗时
    'storage_bytes', json_build_object(
        'model_requests', pg_total_relation_size('model_requests'),
        'indexes', pg_indexes_size('model_requests'),
        'toast', (select pg_total_relation_size(reltoastrelid)
                  from pg_class where oid = 'model_requests'::regclass),
        'trace_per_request', round(avg(coalesce(trace_storage, 0))),
        'request_observation_per_request', round(avg(coalesce(pg_column_size(request_observation_json), 0))),
        'provider_observation_per_request', round(avg(coalesce(pg_column_size(provider_observation_json), 0))),
        'billing_snapshot_per_request', round(avg(coalesce(pg_column_size(billing_snapshot_json), 0))),
        'ops_events', pg_total_relation_size('ops_events'),
        'charge_events', pg_total_relation_size('client_api_key_charge_events')
    ),
    'attempts', coalesce(sum(attempt_count),0), 'cost_usd', sum(cost_amount),
    'charge_events', (select count(*) from client_api_key_charge_events),
    'charged_usd', (select sum(amount_usd) from client_api_key_charge_events),
    'request_leases', (select count(*) from model_request_leases),
    'billing_mismatches', (select count(*) from model_requests m
        full join client_api_key_charge_events e on e.request_id=m.id
        where m.id is null or e.request_id is null
        or coalesce(m.cost_amount,0) <> coalesce(e.amount_usd,0)),
    'bindings', (select count(*) from plugin_endpoint_accounts)
) from measured_requests;
