-- 离线保留原始账号和用户配置，避免后台任务继续读取已退役的凭据
-- 空分组和 Key 的分组绑定仍是授权边界，不能随成员一起删除
do $$
begin
  -- 保持归档快照与删除范围一致，避免刷新令牌或编辑分组、排班时丢失并发更新
  lock table provider_accounts, account_group_accounts, account_schedules in share row exclusive mode;
  if exists (select 1 from provider_accounts where provider_kind = 'openai' and authentication_kind = 'siwc') then
    create table retired_openai_siwc_accounts as
      select a.id as account_id, to_jsonb(a) as account,
        coalesce((
          select jsonb_agg(to_jsonb(m) order by m.account_group_id)
          from account_group_accounts m where m.provider_account_id = a.id
        ), '[]'::jsonb) as memberships,
        to_jsonb(s) as schedule
      from provider_accounts a
      left join account_schedules s on s.account_id = a.id
      where a.provider_kind = 'openai' and a.authentication_kind = 'siwc';

    delete from provider_accounts a using retired_openai_siwc_accounts r where a.id = r.account_id;
    update runtime_settings set config_revision = config_revision + 1, updated_at = greatest(now(), updated_at);
  end if;
end $$;

-- 沿用 OAuth 版本字段和权限数组的 JSONB 开销余量
alter table provider_accounts
  drop constraint provider_accounts_credentials_ck,
  add constraint provider_accounts_credentials_ck check (
    jsonb_typeof(provider_credentials_json) = 'object'
    and octet_length(provider_credentials_json::text) <= 262144
      + case when provider_kind = 'antigravity' and authentication_kind = 'oauth'
             then octet_length('"schema_version": 2, ') else 0 end
      + case when provider_kind = 'openai' and authentication_kind = 'oauth'
                  and jsonb_typeof(provider_credentials_json -> 'scopes') = 'array'
             then 3 * least(131072, jsonb_array_length(provider_credentials_json -> 'scopes')) else 0 end
  );
