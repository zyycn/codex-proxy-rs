-- 间隔数量独立于重试次数，秒数只需能由网关的 u32 无损读取
ALTER TABLE runtime_settings
    ALTER COLUMN overload_retry_delays_seconds SET DEFAULT ARRAY[30, 60, 120]::BIGINT[],
    DROP CONSTRAINT runtime_settings_overload_retry_delays_seconds_check,
    ADD CONSTRAINT runtime_settings_overload_retry_delays_seconds_check
    CHECK ((cardinality(overload_retry_delays_seconds) = 0 OR array_ndims(overload_retry_delays_seconds) = 1)
        AND array_position(overload_retry_delays_seconds, NULL) IS NULL
        AND 0 <= ALL(overload_retry_delays_seconds)
        AND 4294967295 >= ALL(overload_retry_delays_seconds));

-- 只更新新增字段时自动填入的默认值，之后保存过的设置即使恰好等于旧值也保留
UPDATE runtime_settings
SET overload_retry_delays_seconds = DEFAULT
WHERE overload_retry_delays_seconds = ARRAY[3, 6, 12]::BIGINT[]
  AND updated_at <= (SELECT installed_on FROM _sqlx_migrations WHERE version = 61 AND success);
