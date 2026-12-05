-- 空数组表示已加入排班但没有班次，移出排班删除整行
create table account_schedules (
  id bigint generated always as identity primary key,
  account_id text unique references provider_accounts(id) on delete cascade,
  group_id text unique references account_groups(id) on delete cascade,
  shifts jsonb not null check (jsonb_typeof(shifts) = 'array'),
  check (num_nonnulls(account_id, group_id) = 1)
);

alter table runtime_settings add column account_schedule_policy jsonb not null
  default '{"enabled":true,"offShiftSession":"rebind","earlyFinish":false,"limitPercent":80}'::jsonb;
