-- 删除实例保留平台标识，防止新安装的实例接管历史名称和引用
create table plugin_providers (
    provider_kind text primary key check (
        provider_kind collate "C" ~ '^p-[a-z0-9]([a-z0-9-]*[a-z0-9])?$'
        and length(provider_kind) <= 64
    ),
    plugin_id text not null,
    instance_id uuid unique references plugin_instances(id) on delete set null,
    catalog_revision bigint not null default 0 check (catalog_revision >= 0),
    models_json jsonb not null default '[]' check (jsonb_typeof(models_json) = 'array'),
    unique (instance_id, provider_kind)
);

-- 共用账号 ID、分组、计量和代理约束，私有凭据沿用账号 JSONB 文档
alter table provider_accounts
    add column plugin_instance_id uuid,
    add column plugin_resource_key text,
    add column plugin_account_revision bigint,
    add column plugin_unavailable_until timestamptz,
    drop constraint provider_accounts_authentication_kind_ck,
    add constraint provider_accounts_authentication_kind_ck check (
        (plugin_instance_id is null and authentication_kind ~ '^[a-z][a-z0-9_]{0,63}$')
        or (plugin_instance_id is not null
            and octet_length(authentication_kind) between 1 and 128
            and authentication_kind ~ '[^[:space:]]'
            and authentication_kind !~ '[[:cntrl:]]')
    ),
    add constraint provider_accounts_plugin_owner_fk
        foreign key (plugin_instance_id, provider_kind) references plugin_providers(instance_id, provider_kind),
    add constraint provider_accounts_plugin_owner_ck check (
        (plugin_instance_id is null and provider_kind not like 'p-%'
            and plugin_resource_key is null and plugin_account_revision is null
            and plugin_unavailable_until is null)
        or (plugin_instance_id is not null and plugin_resource_key is not null
            and plugin_resource_key collate "C" ~ '^[a-z0-9][a-z0-9_.-]{0,63}$'
            and plugin_account_revision is not null and plugin_account_revision > 0
            and rpm_limit is not null)
    );

create unique index provider_accounts_plugin_resource_idx
    on provider_accounts (plugin_instance_id, plugin_resource_key)
    where plugin_instance_id is not null;

-- 管理、凭据和后台任务只操作内置账号，读写都在数据库内按同一条件过滤
create view builtin_provider_accounts as
    select * from provider_accounts where plugin_instance_id is null
    with local check option;

create view active_plugin_providers as
    select p.provider_kind, p.instance_id, p.catalog_revision, p.models_json,
           i.revision, i.artifact_sha256
    from plugin_providers p
    join plugin_instances i on i.id = p.instance_id
    join plugin_artifacts a on a.sha256 = i.artifact_sha256
    where i.enabled and a.accepted_at is not null and a.plugin_id=p.plugin_id;

-- 账号事实与分组成员必须投影同一范围，防止快照出现悬空成员
create view routing_provider_accounts as
    select id, provider_kind, authentication_kind, model_access_json
    from provider_accounts a
    where plugin_instance_id is null
       or (enabled and exists (select 1 from active_plugin_providers p where p.instance_id = a.plugin_instance_id));

-- 任务绑定由宿主持有，独立于可被插件覆盖或迁移的私有状态
create table plugin_endpoint_accounts (
    instance_id uuid not null references plugin_instances(id) on delete cascade,
    client_api_key_id text not null references client_api_keys(id) on delete cascade,
    task_digest bytea not null check (octet_length(task_digest) = 32),
    provider_account_id text not null references provider_accounts(id) on delete cascade,
    expires_at timestamptz not null,
    primary key (instance_id, client_api_key_id, task_digest)
);

create index plugin_endpoint_accounts_expiry_idx on plugin_endpoint_accounts (expires_at);
create index plugin_endpoint_accounts_key_idx on plugin_endpoint_accounts (client_api_key_id);
create index plugin_endpoint_accounts_account_idx on plugin_endpoint_accounts (provider_account_id);

-- 请求记录保存执行时的平台身份，卸载实例不能级联删除或改写历史
-- 仅放宽插件自定义端点的账号要求，旧行已满足原约束，避免重新扫描请求历史
alter table model_requests
    add column provider_origin text,
    add column provider_instance_id uuid,
    add column provider_operation text,
    drop constraint model_requests_send_state_ck,
    add constraint model_requests_send_state_ck check (
        upstream_send_state in ('not_sent', 'sent', 'ambiguous')
        and (
            (attempt_count = 0 and upstream_send_state = 'not_sent')
            or (
                attempt_count > 0
                and provider_kind is not null
                and (provider_account_ref is not null
                     or (operation = 'provider_http' and provider_kind like 'p-%'))
                and upstream_transport is not null
            )
        )
    ) not valid,
    add constraint model_requests_provider_origin_ck check (
        provider_origin is null or (provider_kind is not null and provider_origin in ('builtin','plugin'))
    ) not valid,
    add constraint model_requests_provider_instance_ck check (
        provider_instance_id is null or provider_origin is not distinct from 'plugin'
    ) not valid,
    add constraint model_requests_provider_operation_ck check (
        provider_operation is null or (
            provider_origin is not null and octet_length(provider_operation) between 1 and 128
            and provider_operation ~ '[^[:space:]]' and provider_operation !~ '[[:cntrl:]]'
        )
    ) not valid;

alter table request_analytics_facts
    add column provider_origin text,
    add column provider_instance_id uuid,
    add column provider_operation text;

-- 保持原视图列顺序，追加本次执行身份
create or replace view model_request_observations as
select mr.id, mr.client_api_key_ref, mr.operation, mr.client_transport, mr.requested_model_id,
       mr.provider_kind, mr.upstream_model_id, mr.service_tier, mr.provider_account_ref,
       mr.upstream_transport, mr.provider_observation_json, mr.attempt_count, mr.upstream_send_state,
       mr.downstream_committed_at, mr.outcome, mr.client_status_code, mr.upstream_status_code,
       mr.client_response_id, mr.upstream_request_id, mr.upstream_response_id, mr.error_kind,
       mr.input_tokens, mr.output_tokens, mr.cached_input_tokens, mr.cache_write_input_tokens,
       mr.reasoning_output_tokens, mr.image_input_tokens, mr.image_output_tokens, mr.total_tokens,
       mr.image_generation_succeeded, mr.cost_source, mr.cost_amount, mr.cost_currency, mr.request_kind,
       mr.image_generation_requested, mr.started_at, mr.recovery_lease_expires_at, mr.completed_at,
       mr.error_details, mr.continuation_affinity_hash, mr.continuation_requested, mr.recovery_request_id,
       mr.recovered_at, mr.recovery_attempt_count, mr.diagnostic_trace_json, mr.billing_snapshot_json,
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
       mr.provider_origin, mr.provider_instance_id, mr.provider_operation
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

-- 来源、实例或操作单独修正也需刷新统计投影
create or replace trigger request_analytics_update after update on model_requests
for each row when (row(
        OLD.id, OLD.started_at, OLD.completed_at, OLD.client_api_key_ref, OLD.provider_account_ref,
        OLD.operation, OLD.provider_kind, OLD.requested_model_id, OLD.upstream_model_id, OLD.outcome,
        OLD.client_status_code, OLD.upstream_status_code, OLD.client_transport, OLD.upstream_transport,
        OLD.attempt_count, OLD.client_response_id, OLD.upstream_response_id, OLD.upstream_request_id,
        OLD.recovered_at, OLD.downstream_committed_at, OLD.request_kind, OLD.image_generation_requested,
        OLD.image_generation_succeeded, OLD.error_kind, OLD.input_tokens, OLD.output_tokens,
        OLD.cached_input_tokens, OLD.cache_write_input_tokens, OLD.reasoning_output_tokens,
        OLD.image_input_tokens, OLD.image_output_tokens, OLD.total_tokens, OLD.cost_source,
        OLD.cost_currency, OLD.cost_amount, OLD.provider_origin, OLD.provider_instance_id,
        OLD.provider_operation
    ) is distinct from row(
        NEW.id, NEW.started_at, NEW.completed_at, NEW.client_api_key_ref, NEW.provider_account_ref,
        NEW.operation, NEW.provider_kind, NEW.requested_model_id, NEW.upstream_model_id, NEW.outcome,
        NEW.client_status_code, NEW.upstream_status_code, NEW.client_transport, NEW.upstream_transport,
        NEW.attempt_count, NEW.client_response_id, NEW.upstream_response_id, NEW.upstream_request_id,
        NEW.recovered_at, NEW.downstream_committed_at, NEW.request_kind, NEW.image_generation_requested,
        NEW.image_generation_succeeded, NEW.error_kind, NEW.input_tokens, NEW.output_tokens,
        NEW.cached_input_tokens, NEW.cache_write_input_tokens, NEW.reasoning_output_tokens,
        NEW.image_input_tokens, NEW.image_output_tokens, NEW.total_tokens, NEW.cost_source,
        NEW.cost_currency, NEW.cost_amount, NEW.provider_origin, NEW.provider_instance_id,
        NEW.provider_operation
    )
    or OLD.billing_snapshot_json is distinct from NEW.billing_snapshot_json
    or OLD.service_tier is distinct from NEW.service_tier
    or OLD.request_observation_json->'timings' is distinct from NEW.request_observation_json->'timings'
    or OLD.request_observation_json->'scheduling' is distinct from NEW.request_observation_json->'scheduling'
    or OLD.request_observation_json->'routing' is distinct from NEW.request_observation_json->'routing')
execute function observe_request_analytics_change();

-- 日级排行只统计单维度的内置账号和 Key。插件汇总另有来源维度
create or replace function sync_request_analytics_1d_counts() returns trigger language plpgsql as $$
declare
    old_day timestamptz;
    new_day timestamptz;
    delta bigint;
    old_counted boolean := false;
    new_counted boolean := false;
begin
    if TG_OP <> 'INSERT' then
        old_counted := OLD.collection in ('account','key')
            and cardinality(OLD.dimensions) = 1;
        old_day := date_bin(interval '1 day',OLD.bucket_start,timestamptz '2000-01-01 UTC');
    end if;
    if TG_OP <> 'DELETE' then
        new_counted := NEW.collection in ('account','key')
            and cardinality(NEW.dimensions) = 1;
        new_day := date_bin(interval '1 day',NEW.bucket_start,timestamptz '2000-01-01 UTC');
    end if;
    if old_counted and new_counted and
        (old_day,OLD.collection,OLD.dimensions[1],OLD.outcome,OLD.schema_version,OLD.histogram_version)
        is not distinct from
        (new_day,NEW.collection,NEW.dimensions[1],NEW.outcome,NEW.schema_version,NEW.histogram_version) then
        delta := NEW.request_count - OLD.request_count;
        if delta <> 0 then
            update request_analytics_1d_counts set request_count=request_count+delta
            where collection=NEW.collection and bucket_start=new_day and dimension=NEW.dimensions[1]
                and outcome=NEW.outcome and schema_version=NEW.schema_version and histogram_version=NEW.histogram_version;
        end if;
        return null;
    end if;
    if old_counted then
        update request_analytics_1d_counts set request_count=request_count-OLD.request_count
        where collection=OLD.collection and bucket_start=old_day and dimension=OLD.dimensions[1]
            and outcome=OLD.outcome and schema_version=OLD.schema_version and histogram_version=OLD.histogram_version;
        delete from request_analytics_1d_counts
        where collection=OLD.collection and bucket_start=old_day and dimension=OLD.dimensions[1]
            and outcome=OLD.outcome and schema_version=OLD.schema_version and histogram_version=OLD.histogram_version
            and request_count=0;
    end if;
    if new_counted then
        insert into request_analytics_1d_counts values(new_day,NEW.collection,NEW.dimensions[1],NEW.outcome,NEW.schema_version,NEW.histogram_version,NEW.request_count)
        on conflict(collection,bucket_start,dimension,outcome,schema_version,histogram_version)
        do update set request_count=request_analytics_1d_counts.request_count+excluded.request_count;
    end if;
    return null;
end;
$$;
