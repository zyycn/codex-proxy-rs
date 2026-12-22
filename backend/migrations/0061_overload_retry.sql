-- 过载等待超限后默认尝试换号，手动间隔按网关的 u32 秒数存储
ALTER TABLE runtime_settings
    ADD COLUMN overload_wait_action TEXT NOT NULL DEFAULT 'switch_account'
        CHECK (overload_wait_action IN ('return_error', 'switch_account', 'retry_same_account')),
    ADD COLUMN overload_retry_delays_seconds BIGINT[] NOT NULL DEFAULT ARRAY[30, 60, 120]::BIGINT[]
        CHECK ((cardinality(overload_retry_delays_seconds) = 0 OR array_ndims(overload_retry_delays_seconds) = 1)
            AND array_position(overload_retry_delays_seconds, NULL) IS NULL
            AND 0 <= ALL(overload_retry_delays_seconds)
            AND 4294967295 >= ALL(overload_retry_delays_seconds));
