-- 视图直接引用旧快照列，先解除依赖。历史诊断不回填，保留用量、费用等请求事实
drop view model_request_observations;

alter table model_requests
    drop column diagnostic_trace_json,
    add column diagnostic_trace_zstd bytea,
    add column continuation_turn_hash text;

-- Zstd 已完成压缩，允许 TOAST 外置但不再尝试二次压缩
alter table model_requests alter column diagnostic_trace_zstd set storage external;

-- 显式列出物理列，保证不同建库路径下的视图列序一致
create view model_request_observations as
select mr.id, mr.client_api_key_ref, mr.operation, mr.client_transport, mr.requested_model_id,
       mr.provider_kind, mr.upstream_model_id, mr.service_tier, mr.provider_account_ref,
       mr.upstream_transport, mr.provider_observation_json, mr.attempt_count,
       mr.upstream_send_state, mr.downstream_committed_at, mr.outcome, mr.client_status_code,
       mr.upstream_status_code, mr.client_response_id, mr.upstream_request_id,
       mr.upstream_response_id, mr.error_kind, mr.input_tokens, mr.output_tokens,
       mr.cached_input_tokens, mr.cache_write_input_tokens, mr.reasoning_output_tokens,
       mr.image_input_tokens, mr.image_output_tokens, mr.total_tokens,
       mr.image_generation_succeeded, mr.cost_source, mr.cost_amount, mr.cost_currency,
       mr.request_kind, mr.image_generation_requested, mr.started_at, mr.recovery_lease_expires_at,
       mr.completed_at, mr.error_details, mr.continuation_affinity_hash, mr.continuation_requested,
       mr.recovery_request_id, mr.recovered_at, mr.recovery_attempt_count, mr.billing_snapshot_json,
       mr.request_observation_json,
       coalesce(lease.lease_expires_at, mr.recovery_lease_expires_at) as effective_recovery_lease_expires_at,
       (mr.request_observation_json #>> '{request,configRevision}')::bigint as config_revision,
       (mr.request_observation_json #>> '{request,protocol}') as protocol,
       (mr.request_observation_json #>> '{request,endpoint}') as endpoint,
       (mr.request_observation_json #>> '{account,name}') as provider_account_name_snapshot,
       (mr.request_observation_json #>> '{account,email}') as provider_account_email_snapshot,
       (mr.request_observation_json #>> '{account,authenticationKind}') as provider_account_authentication_kind_snapshot,
       (mr.request_observation_json #>> '{routing,scope}') as routing_scope,
       array(select jsonb_array_elements_text(mr.request_observation_json #> '{routing,groupRefs}')) as routing_group_refs,
       (mr.request_observation_json #> '{routing,groupNamesSnapshot}') as routing_group_names_snapshot,
       (mr.request_observation_json #>> '{error,providerErrorCode}') as provider_error_code,
       (mr.request_observation_json #>> '{error,message}') as error_message,
       (mr.request_observation_json #>> '{error,retryAfterMs}')::bigint as retry_after_ms,
       (mr.request_observation_json #>> '{request,clientIp}')::inet as client_ip,
       (mr.request_observation_json #>> '{request,userAgent}') as user_agent,
       (mr.request_observation_json #>> '{request,reasoningEffort}') as reasoning_effort,
       (mr.request_observation_json #>> '{request,reasoningPreset}') as reasoning_preset,
       (mr.request_observation_json #>> '{request,subagentKind}') as subagent_kind,
       (mr.request_observation_json #>> '{request,compact}')::boolean as compact,
       measured.transport_decision_wait_ms as transport_decision_wait_ms,
       measured.connect_ms as connect_ms,
       measured.headers_ms as headers_ms,
       measured.first_event_ms as first_event_ms,
       measured.first_reasoning_ms as first_reasoning_ms,
       measured.first_text_ms as first_text_ms,
       measured.first_token_ms as first_token_ms,
       measured.latency_ms as latency_ms,
       measured.provider_processing_ms as provider_processing_ms,
       measured.admission_decision_ms as admission_decision_ms,
       measured.account_selection_wait_ms as account_selection_wait_ms,
       measured.capacity_used_slots as capacity_used_slots,
       measured.capacity_total_slots as capacity_total_slots,
       (mr.request_observation_json #>> '{transport,httpVersion}') as http_version,
       (mr.request_observation_json #>> '{transport,websocketPool}') as websocket_pool,
       (mr.request_observation_json #>> '{transport,connection,id}') as upstream_connection_id,
       (mr.request_observation_json #>> '{transport,connection,exitReason}') as upstream_connection_exit_reason,
       (mr.request_observation_json #>> '{transport,connection,ageMs}')::bigint as upstream_connection_age_ms,
       (mr.request_observation_json #>> '{transport,connection,idleMs}')::bigint as upstream_connection_idle_ms,
       (mr.request_observation_json #>> '{response,responseModel}') as upstream_response_model,
       (mr.request_observation_json #>> '{continuation,previousResponseIdHash}') as continuation_previous_response_id_hash,
       (mr.request_observation_json #>> '{continuation,unavailableReason}') as continuation_unavailable_reason,
       (mr.request_observation_json #>> '{recovery,retryDelayMs}')::bigint as recovery_retry_delay_ms,
       (mr.request_observation_json #>> '{recovery,totalLatencyMs}')::bigint as recovery_total_latency_ms,
       (mr.request_observation_json #>> '{timings,upstream,apiOverheadMs}')::double precision as upstream_api_overhead_ms,
       (mr.request_observation_json #>> '{timings,upstream,engineMs}')::double precision as upstream_engine_ms,
       (mr.request_observation_json #>> '{timings,upstream,engineIapiTtftMs}')::double precision as upstream_engine_iapi_ttft_ms,
       (mr.request_observation_json #>> '{timings,upstream,engineServiceTtftMs}')::double precision as upstream_engine_service_ttft_ms,
       (mr.request_observation_json #>> '{timings,upstream,engineIapiTbtMs}')::double precision as upstream_engine_iapi_tbt_ms,
       (mr.request_observation_json #>> '{timings,upstream,engineServiceTbtMs}')::double precision as upstream_engine_service_tbt_ms,
       measured.upstream_response_ms as upstream_response_ms,
       mr.request_observation_json #>> '{request,clientApiKeyNameSnapshot}' as client_api_key_name_snapshot,
       mr.request_observation_json #>> '{account,planTypeSnapshot}' as provider_account_plan_type_snapshot,
       mr.request_observation_json #>> '{account,notesSnapshot}' as provider_account_notes_snapshot,
       mr.request_observation_json #>> '{account,planTypeDisplaySnapshot}' as provider_account_plan_type_display_snapshot,
       mr.provider_origin, mr.provider_instance_id, mr.provider_operation,
       mr.diagnostic_trace_zstd, mr.continuation_turn_hash
from model_requests mr
left join model_request_leases lease on lease.request_id = mr.id
cross join lateral (
  select (mr.request_observation_json #>> '{timings,local,transportDecisionWaitMs}')::bigint as transport_decision_wait_ms,
         (mr.request_observation_json #>> '{timings,local,connectMs}')::bigint as connect_ms,
         (mr.request_observation_json #>> '{timings,local,headersMs}')::bigint as headers_ms,
         (mr.request_observation_json #>> '{timings,local,firstEventMs}')::bigint as first_event_ms,
         (mr.request_observation_json #>> '{timings,local,firstReasoningMs}')::bigint as first_reasoning_ms,
         (mr.request_observation_json #>> '{timings,local,firstTextMs}')::bigint as first_text_ms,
         (mr.request_observation_json #>> '{timings,local,firstTokenMs}')::bigint as first_token_ms,
         (mr.request_observation_json #>> '{timings,local,latencyMs}')::bigint as latency_ms,
         (mr.request_observation_json #>> '{timings,upstream,processingMs}')::bigint as provider_processing_ms,
         (mr.request_observation_json #>> '{scheduling,admissionDecisionMs}')::bigint as admission_decision_ms,
         (mr.request_observation_json #>> '{scheduling,accountSelectionWaitMs}')::bigint as account_selection_wait_ms,
         (mr.request_observation_json #>> '{scheduling,capacityUsedSlots}')::bigint as capacity_used_slots,
         (mr.request_observation_json #>> '{scheduling,capacityTotalSlots}')::bigint as capacity_total_slots,
         (mr.request_observation_json #>> '{timings,upstream,responseMs}')::bigint as upstream_response_ms
) measured;

alter table outbound_proxies
    add column disabled_policy text not null default 'deployment_default'
    check (disabled_policy in ('deployment_default', 'pause_accounts'));

create view account_outbound_proxies as
select p.*, (not p.enabled and p.disabled_policy = 'pause_accounts') as requests_blocked
from outbound_proxies p;

-- 权限快照须覆盖所有绑定，包括退出路由后仍被连接持有的账号。
-- 独立插件账号沿用原有约束，禁用代理时禁止回退。
create view egress_blocked_provider_accounts as
select a.id from provider_accounts a
join account_outbound_proxies p on p.id = a.outbound_proxy_id
where p.requests_blocked or (a.plugin_instance_id is not null and not p.enabled);

-- 按平台和任务分别领取计划时刻，保留已有 OpenAI 预热进度
create table provider_task_cursors (
    provider text not null,
    task text not null,
    last_slot timestamptz not null,
    primary key (provider, task)
);

insert into provider_task_cursors (provider, task, last_slot)
select 'openai', 'warmup', account_warmup_cursor from runtime_settings
where account_warmup_cursor is not null;

alter table runtime_settings drop column account_warmup_cursor;
