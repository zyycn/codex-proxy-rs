alter table runtime_settings
    alter column quota_reset_window_weights_json
    set default '{"fiveHour":0,"weekly":0,"monthly":0,"toleranceMinutes":0}'::jsonb;

-- 保留已配置的窗口系数，默认严格按重置时间排序
update runtime_settings
set quota_reset_window_weights_json = quota_reset_window_weights_json || '{"toleranceMinutes":0}'::jsonb,
    settings_revision = config_revision + 1,
    config_revision = config_revision + 1,
    updated_at = now()
where not (quota_reset_window_weights_json ? 'toleranceMinutes');
