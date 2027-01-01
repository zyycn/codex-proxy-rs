-- 独立测试库中只有本轮请求。按请求 ID 对账，避免总额抵消单笔差异。
select json_build_object(
    'requests', count(*), 'running', count(*) filter(where outcome='running'),
    'attempts', coalesce(sum(attempt_count),0), 'cost_usd', sum(cost_amount),
    'charge_events', (select count(*) from client_api_key_charge_events),
    'charged_usd', (select sum(amount_usd) from client_api_key_charge_events),
    'request_leases', (select count(*) from model_request_leases),
    'billing_mismatches', (select count(*) from model_requests m
        full join client_api_key_charge_events e on e.request_id=m.id
        where m.id is null or e.request_id is null
        or coalesce(m.cost_amount,0) <> coalesce(e.amount_usd,0)),
    'bindings', (select count(*) from plugin_endpoint_accounts)
) from model_requests;
