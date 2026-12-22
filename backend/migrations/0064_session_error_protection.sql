-- 会话策略单独推进版本，账号保护和其他设置变动不影响会话计数
ALTER TABLE runtime_settings
    ADD COLUMN session_error_protection_json JSONB NOT NULL DEFAULT
        '{"enabled":false,"rules":[],"threshold":3,"windowSeconds":600,"durationSeconds":3600,"message":"This session is frozen. Try again in {remaining_seconds} seconds"}'::jsonb,
    ADD COLUMN session_error_protection_revision BIGINT NOT NULL DEFAULT 1 CHECK (session_error_protection_revision > 0);
