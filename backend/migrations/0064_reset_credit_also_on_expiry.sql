-- 仅按周额度用卡时可额外启用独立的临期触发，已有账号沿用原策略
alter table runtime_settings
  add column reset_credit_also_on_expiry boolean not null default false,
  add constraint runtime_settings_reset_credit_trigger_check
    check (not reset_credit_also_on_expiry or reset_credit_on_low_weekly_quota);
