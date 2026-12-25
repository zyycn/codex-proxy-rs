-- 按额度快照记录最后一个模型组拒绝的截止时间，整号耗尽仍按首个可恢复组判断
alter table provider_accounts add column quota_group_limited_until timestamptz
  check (quota_group_limited_until is null or quota_observed_at is not null);

-- 已有 Antigravity 快照中的 SystemTime 按 Unix 秒和纳秒存储
update provider_accounts
set quota_group_limited_until = (
  select max(to_timestamp((deadline->>'secs_since_epoch')::double precision)
    + ((deadline->>'nanos_since_epoch')::integer / 1000) * interval '1 microsecond')
  from jsonb_path_query(provider_quota_json, '$.group_denials.*.until') as deadline
  where deadline->>'secs_since_epoch' ~ '^[0-9]{1,11}$'
    and deadline->>'nanos_since_epoch' ~ '^[0-9]{1,9}$'
)
where provider_kind = 'antigravity' and authentication_kind = 'oauth'
  and quota_observed_at is not null and provider_quota_json ? 'group_denials';
