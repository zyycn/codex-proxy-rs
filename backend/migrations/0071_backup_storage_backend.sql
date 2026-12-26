-- 现有配置沿用 S3，GCS 只保存桶和前缀
alter table backup_settings
  add column storage_backend text not null default 's3',
  add constraint backup_settings_backend_ck check (
    storage_backend = 's3'
    or (
      storage_backend = 'gcs'
      and bucket is not null
      and prefix is not null
      and endpoint is null
      and region is null
      and access_key_id is null
      and secret_access_key is null
      and not force_path_style
    )
  ),
  drop constraint backup_settings_schedule_ck,
  add constraint backup_settings_schedule_ck check (
    (cron_expression is null or cron_expression ~ '^[^[:space:]]+([[:space:]]+[^[:space:]]+){4}$')
    and (
      schedule_timezone is null
      or (octet_length(schedule_timezone) between 1 and 64 and schedule_timezone !~ '[[:cntrl:]]')
    )
    and retention_days >= 0
    and retention_count >= 0
    and (
      not schedule_enabled
      or (
        bucket is not null
        and prefix is not null
        and (
          storage_backend = 'gcs'
          or (
            endpoint is not null
            and region is not null
            and access_key_id is not null
            and secret_access_key is not null
          )
        )
        and cron_expression is not null
        and schedule_timezone is not null
        and last_verified_at is not null
      )
    )
  );
