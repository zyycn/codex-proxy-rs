ALTER TABLE runtime_settings
    ADD COLUMN antigravity_background_refresh boolean NOT NULL DEFAULT true;

alter table provider_accounts add column quota_exhaustion_deadline timestamptz
  check (quota_exhaustion_deadline is null or quota_access_state = 'exhausted'
    or quota_evidence is not distinct from 'credits_available');

-- 已有 Antigravity 快照也应在首个模型可重试时释放整号，点数策略切换沿用同一截止时间
update provider_accounts
set quota_exhaustion_deadline = least(
  quota_reset_at,
  case when quota_reset_at is null or jsonb_path_exists(
    provider_quota_json, '$.models.* ? (!exists(@.resetTime) || @.resetTime == null)'
  ) then quota_access_observed_at + interval '5 minutes' end
)
where provider_kind = 'antigravity' and authentication_kind = 'oauth'
  and (quota_access_state = 'exhausted' or quota_evidence = 'credits_available');
