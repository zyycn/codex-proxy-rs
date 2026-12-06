-- 平台设置从各 Provider 的默认值开始，RC 的账号查询开关随旧列移除
alter table runtime_settings
  drop column antigravity_background_refresh,
  add column provider_settings_json jsonb not null default '{}'::jsonb
    check (jsonb_typeof(provider_settings_json) = 'object');
