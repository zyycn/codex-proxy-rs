-- 亲和配置改用 JSON，保留优先模式，旧宽松模式统一采用严格行为
alter table runtime_settings
  drop constraint runtime_settings_account_affinity_check,
  alter column account_affinity drop default;

alter table runtime_settings
  alter column account_affinity type jsonb
    using jsonb_build_object('mode', case
      when account_affinity = 'preferred' then 'preferred'
      else 'strict'
    end);

alter table runtime_settings rename column account_affinity to account_affinity_json;

alter table runtime_settings
  alter column account_affinity_json set default '{"mode":"strict"}'::jsonb,
  add constraint runtime_settings_account_affinity_check check (
    (jsonb_typeof(account_affinity_json) = 'object'
      and jsonb_typeof(account_affinity_json -> 'mode') = 'string') is true
  );
