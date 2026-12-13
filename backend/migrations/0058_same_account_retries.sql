-- 每个请求在同一账号上的额外瞬态重试次数，不含首次尝试
ALTER TABLE runtime_settings
    ADD COLUMN max_same_account_retries BIGINT NOT NULL DEFAULT 3
    CHECK (max_same_account_retries BETWEEN 0 AND 31);
