-- 0069 的视图继承了建库时的物理列序，历史库的 last_error_message 在 updated_at 之后
-- 只重建这一种投影，避免后续在线升级把合法的旧列序识别为结构冲突
do $$
declare
    target constant regclass := 'builtin_provider_accounts'::regclass;
    projection constant text[] := '{
        id, provider_kind, name, email, upstream_user_id, upstream_account_id, plan_type,
        authentication_kind, provider_credentials_json, credential_revision, has_refresh_token,
        access_token_expires_at, next_refresh_at, enabled, credential_state, provider_quota_json,
        last_error_message, credential_observed_at, quota_observed_at, created_at, updated_at,
        quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at,
        last_error_reason, concurrency_limit, weight, outbound_proxy_url, outbound_proxy_id,
        notes, model_access_json, reset_credit_automation_json, reset_credit_next_run_at,
        auto_use_quota_credits, quota_settings, quota_paused, quota_warmup_state,
        quota_warmup_revision, quota_limit_window_minutes, platform_icon,
        quota_exhaustion_deadline, quota_group_limited_until, rpm_limit, plugin_instance_id,
        plugin_resource_key, plugin_account_revision, plugin_unavailable_until
    }';
    actual text[];
begin
    lock table builtin_provider_accounts in access exclusive mode;
    select array_agg(attname::text order by attnum) into actual
    from pg_catalog.pg_attribute
    where attrelid = target and attnum > 0 and not attisdropped;

    if actual = projection then
        return;
    end if;
    if array_position(actual, 'last_error_message') is distinct from array_position(actual, 'updated_at') + 1
       or array_remove(actual, 'last_error_message')
          is distinct from array_remove(projection, 'last_error_message') then
        raise exception 'unexpected column layout in builtin_provider_accounts';
    end if;

    -- RESTRICT 保护依赖视图。单独授权、触发器和规则会随视图删除，需提前拦截
    if exists (select from pg_catalog.pg_class
               where oid = target and (relowner <> current_user::regrole
                   or relacl <> acldefault('r', relowner)
                   or reloptions is distinct from array['check_option=local']))
       or exists (select from pg_catalog.pg_attribute where attrelid = target and attacl is not null)
       or exists (select from pg_catalog.pg_trigger where tgrelid = target and not tgisinternal)
       or exists (select from pg_catalog.pg_rewrite where ev_class = target and rulename <> '_RETURN') then
        raise exception 'cannot rebuild customized view builtin_provider_accounts';
    end if;

    drop view builtin_provider_accounts restrict;
    execute format('create view builtin_provider_accounts as
                    select %s from provider_accounts
                    where plugin_instance_id is null
                    with local check option', array_to_string(projection, ', '));
end;
$$;
