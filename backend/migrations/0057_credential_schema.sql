-- 保留 256 KiB 载荷上限，仅为新增版本字段和权限数组的 JSONB 文本开销留空间
-- 每个 scope 多一对引号，分隔符从一个空格变为逗号加空格
-- 每项至少一个字符，按 256 KiB 空格分隔文本能容纳的最大项数封顶
alter table provider_accounts
  drop constraint provider_accounts_credentials_ck,
  add constraint provider_accounts_credentials_ck check (
    jsonb_typeof(provider_credentials_json) = 'object'
    and octet_length(provider_credentials_json::text) <= 262144
      + case when (provider_kind, authentication_kind) in (('openai', 'siwc'), ('antigravity', 'oauth'))
             then octet_length('"schema_version": 2, ') else 0 end
      + case when provider_kind = 'openai' and authentication_kind in ('oauth', 'siwc')
                  and jsonb_typeof(provider_credentials_json -> 'scopes') = 'array'
             then 3 * least(131072, jsonb_array_length(provider_credentials_json -> 'scopes')) else 0 end
  );

-- 只规范内置账号的凭据 JSON，令牌和身份未轮换，保留凭据 revision、刷新计划与关联快照
with material as (
  select id, provider_kind, authentication_kind, provider_credentials_json as data,
         case when provider_kind = 'openai' and authentication_kind = 'oauth'
              then provider_credentials_json ->> 'oauth_scope'
              else provider_credentials_json ->> 'scope' end as scope_text
  from provider_accounts
  where (provider_kind, authentication_kind) in (
    ('openai', 'oauth'), ('openai', 'siwc'), ('openai', 'api_key'),
    ('xai', 'oauth'), ('xai', 'api_key'),
    ('antigravity', 'oauth'), ('antigravity', 'api_key')
  ) and (not provider_credentials_json ? 'schema_version' or provider_credentials_json -> 'schema_version' = '1'::jsonb)
), normalized as (
  select *, case when scope_text is null then null
                 else to_jsonb(array_remove(regexp_split_to_array(scope_text, '[[:space:]]+'), '')) end as scopes
  from material
)
update provider_accounts as a
set provider_credentials_json = (
  case
    when n.provider_kind = 'openai' and n.authentication_kind = 'oauth' then
      jsonb_strip_nulls(jsonb_build_object('client_id', n.data -> 'oauth_client_id', 'scopes', n.scopes))
        || (n.data - 'oauth_client_id' - 'oauth_scope')
    when n.provider_kind = 'openai' and n.authentication_kind = 'api_key' then
      n.data - 'upstream_info_enabled'
    when (n.provider_kind, n.authentication_kind) in (('openai', 'siwc'), ('xai', 'oauth')) then
      jsonb_build_object('scopes', n.scopes) || (n.data - 'scope')
    else n.data
  end
) || '{"schema_version":2}'::jsonb
from normalized as n
where a.id = n.id;
