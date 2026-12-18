-- 上游容量拒绝的建议等待超限时，可选按自定义间隔重试同账号
ALTER TABLE runtime_settings
    ADD COLUMN retry_overload_on_same_account BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN overload_retry_delays_seconds BIGINT[] NOT NULL DEFAULT ARRAY[3, 6, 12]::BIGINT[]
    CHECK (cardinality(overload_retry_delays_seconds) BETWEEN 1 AND 31
        AND array_ndims(overload_retry_delays_seconds) = 1
        AND array_position(overload_retry_delays_seconds, NULL) IS NULL
        AND 1 <= ALL(overload_retry_delays_seconds)
        AND 60 >= ALL(overload_retry_delays_seconds));
