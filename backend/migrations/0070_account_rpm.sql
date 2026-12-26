-- 未单独设置的账号继承全局 RPM，0 表示不限
alter table runtime_settings
  add column max_rpm_per_account bigint not null default 0
    check (max_rpm_per_account between 0 and 4294967295);

alter table provider_accounts
  add column rpm_limit bigint check (rpm_limit between 0 and 4294967295);
